"""Reproducibility and safety checks for `scripts/release.py` (F-057).

Every key and archive is created in a temporary directory. No test contacts a
host, publishes an artefact or uses a real signing key.
"""

import gzip
import hashlib
import importlib.util
import io
import json
import os
import pathlib
import shutil
import subprocess
import tarfile
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "release.py"

SPEC = importlib.util.spec_from_file_location("release_script", SCRIPT)
release = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(release)

TARGET = "x86_64-unknown-linux-gnu"
VERSION = "0.1.0"


def fake_binary(directory: pathlib.Path) -> pathlib.Path:
    path = directory / "postquay-fake"
    path.write_bytes(b"#!/bin/sh\nexit 0\n")
    path.chmod(0o755)
    return path


class DownloadSiteTests(unittest.TestCase):
    @unittest.skipIf(os.name == "nt", "the site is published from Linux")
    def test_a_new_release_keeps_the_key_rotation(self):
        workflow = (ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        clean = [line.strip() for line in workflow.splitlines() if "find public" in line]
        self.assertEqual(len(clean), 1)
        with tempfile.TemporaryDirectory() as temp:
            stable = pathlib.Path(temp) / "public" / TARGET / "stable"
            pinned = stable.parent / "releases" / VERSION
            for folder in (stable, pinned):
                folder.mkdir(parents=True)
                (folder / "manifest.json").write_text("{}", encoding="utf-8")
            for name in ("rotation.json", "rotation.json.sig", "old.tar.gz"):
                (stable / name).write_text("{}", encoding="utf-8")
            subprocess.run(["sh", "-c", clean[0]], cwd=temp, check=True)
            left = sorted(path.name for path in stable.iterdir())
            self.assertEqual(left, ["rotation.json", "rotation.json.sig"])
            self.assertTrue((pinned / "manifest.json").exists())


    def test_only_a_pushed_tag_is_published(self):
        # A manual run may be started on a tag as well, and is a rehearsal.
        workflow = (ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        self.assertIn("\n  push:\n    tags: ['v[0-9]*']\n  workflow_dispatch:\n", workflow)
        self.assertIn(
            "environment: ${{ github.event_name == 'push' && 'release' || 'rehearsal' }}",
            workflow,
        )
        publish = workflow.split("\n  publish:\n")[1].split("steps:")[0]
        self.assertIn("if: github.event_name == 'push'\n", publish)

    @unittest.skipIf(os.name == "nt", "the site is published from Linux")
    def test_a_publication_that_stopped_after_the_push_can_go_on(self):
        lines = (ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8").splitlines()
        at = lines.index("      - name: Push to the download site") + 2
        script = []
        for line in lines[at:]:
            if line and not line.startswith(" " * 10):
                break
            script.append(line[10:])
        script = "git() { echo \"git $*\"; }\n" + "\n".join(script)
        with tempfile.TemporaryDirectory() as temp:
            temp = pathlib.Path(temp)
            release = temp / "site" / TARGET / "releases" / VERSION
            release.mkdir(parents=True)
            (temp / "public").mkdir()
            (release / "manifest.json").write_text("{}", encoding="utf-8")

            def publish():
                return subprocess.run(
                    ["bash", "-e", "-c", script],
                    cwd=temp,
                    env={**os.environ, "GITHUB_REF_NAME": "v" + VERSION},
                    capture_output=True,
                    text=True,
                )

            first = publish()
            self.assertEqual(first.returncode, 0, first.stderr)
            self.assertIn("git push", first.stdout)
            again = publish()
            self.assertEqual((again.returncode, again.stdout), (0, ""), again.stderr)
            stable = pathlib.Path(TARGET) / "stable" / "manifest.json"
            for site, seq in (("site", 2), ("public", 3)):
                (temp / site / stable).parent.mkdir(parents=True, exist_ok=True)
                (temp / site / stable).write_text(json.dumps({"release_seq": seq}), encoding="utf-8")
            shutil.rmtree(temp / "public" / TARGET / "releases")
            older = publish()
            self.assertEqual(older.returncode, 1, older.stdout)
            self.assertIn("a newer release", older.stderr)
            kept = json.loads((temp / "public" / stable).read_text(encoding="utf-8"))
            self.assertEqual(kept["release_seq"], 3)
            (temp / "public" / stable).write_text(json.dumps({"release_seq": 1}), encoding="utf-8")
            newer = publish()
            self.assertEqual(newer.returncode, 0, newer.stderr)
            (release / "manifest.json").write_text("another build", encoding="utf-8")
            other = publish()
            self.assertEqual(other.returncode, 1)
            self.assertIn("already published", other.stderr)
        workflow = "\n".join(lines)
        self.assertLess(workflow.index("git push"), workflow.index("/pages/builds"))
        self.assertIn("pages: write", workflow)


class ReleaseScriptTests(unittest.TestCase):
    def test_archive_is_reproducible_and_fixed(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = pathlib.Path(temp)
            binary = fake_binary(temp)
            first = release.build_release(
                target=TARGET,
                version=VERSION,
                out=temp / "out1",
                binary=binary,
                source_date_epoch=0,
            )
            second = release.build_release(
                target=TARGET,
                version=VERSION,
                out=temp / "out2",
                binary=binary,
                source_date_epoch=0,
            )
            first_bytes = pathlib.Path(first["archive"]).read_bytes()
            second_bytes = pathlib.Path(second["archive"]).read_bytes()
            self.assertEqual(first_bytes, second_bytes)
            self.assertEqual(first["sha256"], second["sha256"])
            self.assertEqual(
                first["sha256"], hashlib.sha256(first_bytes).hexdigest()
            )

            # gzip: no timestamp and no embedded filename.
            self.assertEqual(first_bytes[:2], b"\x1f\x8b")
            self.assertEqual(int.from_bytes(first_bytes[4:8], "little"), 0)
            self.assertEqual(first_bytes[3], 0)

            with tarfile.open(fileobj=io.BytesIO(gzip.decompress(first_bytes))) as tar:
                members = tar.getmembers()
            names = [member.name for member in members]
            self.assertEqual(
                names,
                [
                    f"postquay-{VERSION}-{TARGET}",
                    f"postquay-{VERSION}-{TARGET}/postquay",
                ],
            )
            for member in members:
                self.assertEqual(member.mtime, 0)
                self.assertEqual(member.uid, 0)
                self.assertEqual(member.gid, 0)
                self.assertEqual(member.uname, "")
                self.assertEqual(member.gname, "")
                self.assertEqual(member.mode, 0o755)

    def test_manifest_is_canonical_and_schema_bounded(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = pathlib.Path(temp)
            binary = fake_binary(temp)
            result = release.build_release(
                target=TARGET,
                version=VERSION,
                out=temp / "out",
                binary=binary,
                source_date_epoch=0,
                release_seq=7,
                notes="synthetic",
            )
            raw = pathlib.Path(result["manifest"]).read_bytes()
            value = release.json.loads(raw)
            self.assertEqual(raw, release.canonical_json(value))
            self.assertEqual(value["format_version"], 1)
            self.assertEqual(value["release_seq"], 7)
            self.assertEqual(value["target"], TARGET)
            self.assertEqual(value["channel"], "stable")
            self.assertEqual(value["local_schema_min"], 1)
            self.assertEqual(value["local_schema_max"], 27)
            self.assertEqual(value["protocol_major"], 1)
            self.assertEqual(value["archive"], f"postquay-{VERSION}-{TARGET}.tar.gz")
            self.assertEqual(
                value["sha256"], hashlib.sha256(pathlib.Path(result["archive"]).read_bytes()).hexdigest()
            )
            self.assertTrue(raw.startswith(b'{"archive":'))

    def test_build_without_signing_key_writes_no_private_key(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = pathlib.Path(temp)
            binary = fake_binary(temp)
            result = release.build_release(
                target=TARGET,
                version=VERSION,
                out=temp / "out",
                binary=binary,
                source_date_epoch=0,
            )
            self.assertFalse(result["signed"])
            for path in (temp / "out").rglob("*"):
                if path.is_file():
                    self.assertNotIn("PRIVATE KEY", path.read_text(encoding="utf-8", errors="ignore"))
                    self.assertNotIn(path.name, {"id_ed25519", "id_rsa", "signing.key"})

    @unittest.skipIf(os.name == "nt", "Windows has no owner-only file mode")
    def test_signing_key_must_be_owner_only_and_signature_verifies(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = pathlib.Path(temp)
            binary = fake_binary(temp)
            key = temp / "key"
            subprocess.run(
                ["ssh-keygen", "-t", "ed25519", "-N", "", "-f", str(key)],
                check=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            key.chmod(0o644)
            with self.assertRaises(SystemExit):
                release.build_release(
                    target=TARGET,
                    version=VERSION,
                    out=temp / "refused",
                    binary=binary,
                    signing_key=key,
                    source_date_epoch=0,
                )

            key.chmod(0o600)
            result = release.build_release(
                target=TARGET,
                version=VERSION,
                out=temp / "out",
                binary=binary,
                signing_key=key,
                key_id="test-key",
                source_date_epoch=0,
            )
            self.assertTrue(result["signed"])
            signature = pathlib.Path(result["manifest"]).with_name("manifest.json.sig")
            self.assertTrue(signature.is_file())
            self.assertTrue(signature.read_bytes().startswith(b"-----BEGIN SSH SIGNATURE-----"))
            stable_signature = pathlib.Path(result["stable"]).with_name("stable.json.sig")
            self.assertEqual(signature.read_bytes(), stable_signature.read_bytes())

            public_key = pathlib.Path(str(key) + ".pub").read_text(encoding="utf-8").strip()
            allowed = temp / "allowed_signers"
            allowed.write_text(f"test-key {public_key}\n", encoding="utf-8")
            verified = subprocess.run(
                [
                    "ssh-keygen",
                    "-Y",
                    "verify",
                    "-f",
                    str(allowed),
                    "-I",
                    "test-key",
                    "-n",
                    "postquay-release",
                    "-s",
                    str(signature),
                ],
                input=pathlib.Path(result["manifest"]).read_bytes(),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            self.assertEqual(verified.returncode, 0, verified.stderr.decode())

    def test_a_rotation_is_signed_for_every_target(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = pathlib.Path(temp)
            old = release.keygen(temp / "old")["private_key"]
            new = release.keygen(temp / "new")["public_key"]
            with self.assertRaises(SystemExit):
                release.rotate(old, temp / "site", 1)
            with self.assertRaises(SystemExit):
                release.rotate(old, temp / "site", 0, add_key=new)
            with self.assertRaises(SystemExit):
                release.rotate(temp / "missing", temp / "site", 1, add_key=new)
            self.assertFalse((temp / "site").exists())
            # The operator works in the folder that is published.
            before = os.getcwd()
            os.chdir(temp)
            try:
                release.rotate("old", "here", 1, add_key="new.pub")
            finally:
                os.chdir(before)
            self.assertEqual(
                len(list((temp / "here").rglob("rotation.json.sig"))),
                len(release.SUPPORTED_TARGETS),
            )
            result = release.rotate(old, temp / "site", 1, add_key=new)
            self.assertEqual(len(result["rotation"]), len(release.SUPPORTED_TARGETS))
            for path in map(pathlib.Path, result["rotation"]):
                self.assertEqual(path.parent.name, "stable")
                content = json.loads(path.read_text(encoding="utf-8"))
                self.assertEqual(content["rotation_seq"], 1)
                self.assertEqual(content["revoke_keys"], [])
                self.assertEqual(
                    content["add_keys"][0]["key_id"],
                    release._signing_key_id(temp / "new"),
                )
                signature = path.with_name("rotation.json.sig").read_bytes()
                self.assertTrue(signature.startswith(b"-----BEGIN SSH SIGNATURE-----"))

    def test_keygen_writes_a_disposable_key_outside_the_repository(self):
        with tempfile.TemporaryDirectory() as temp:
            key = pathlib.Path(temp) / "operator-key"
            result = release.keygen(key)
            self.assertTrue(pathlib.Path(result["private_key"]).is_file())
            self.assertTrue(pathlib.Path(result["public_key"]).is_file())
            if os.name == "posix":
                self.assertEqual(key.stat().st_mode & 0o777, 0o600)
            with self.assertRaises(SystemExit):
                release.keygen(key)
            with self.assertRaises(SystemExit):
                release.keygen(ROOT / "should-not-exist-key")
            self.assertFalse((ROOT / "should-not-exist-key").exists())

    def test_unsupported_targets_are_refused(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = pathlib.Path(temp)
            binary = fake_binary(temp)
            for target in ("x86_64-pc-windows-msvc", "unknown-target"):
                with self.assertRaises(SystemExit):
                    release.build_release(
                        target=target,
                        version=VERSION,
                        out=temp / "out",
                        binary=binary,
                        source_date_epoch=0,
                    )

    def test_expired_metadata_before_creation_is_refused(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = pathlib.Path(temp)
            binary = fake_binary(temp)
            with self.assertRaises(SystemExit):
                release.build_release(
                    target=TARGET,
                    version=VERSION,
                    out=temp / "out",
                    binary=binary,
                    source_date_epoch=0,
                    expires_at="1970-01-01T00:00:00Z",
                )

    def test_script_never_uses_the_network(self):
        source = SCRIPT.read_text(encoding="utf-8")
        for marker in ("urllib", "http.client", "socket", "requests", "https://", "http://"):
            self.assertNotIn(marker, source)


if __name__ == "__main__":
    unittest.main()
