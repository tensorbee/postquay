#!/usr/bin/env python3
"""Reproducible release archives, manifests and OpenSSH signatures (F-057).

The script is stdlib-only Python 3.10+. It builds one tar.gz per supported Unix
target with sorted entries, fixed mtime 0, owner/group 0, mode 0755 and a gzip
header without a timestamp or filename, so the archive bytes are reproducible
for a given input binary. It writes canonical JSON manifests and signs them as
`sshsig` signatures in the `postquay-release` namespace with `ssh-keygen`.

It never publishes, uploads or contacts a host. It signs only with a key path the
operator passes and never generates or stores a production key during `build`.
The separate `keygen` helper writes a disposable Ed25519 keypair outside the
repository for the operator runbook; tests use a temporary directory.
"""

from __future__ import annotations

import argparse
import datetime
import gzip
import hashlib
import io
import json
import os
import pathlib
import re
import subprocess
import sys
import tarfile
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
NAMESPACE = "postquay-release"
SUPPORTED_TARGETS = {
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
}
DEFAULT_CHANNEL = "stable"
DEFAULT_LOCAL_SCHEMA_MIN = 1
DEFAULT_LOCAL_SCHEMA_MAX = 25
DEFAULT_PROTOCOL_MAJOR = 1


def canonical_json(value: dict) -> bytes:
    """Sorted keys, no insignificant whitespace, no trailing newline."""
    return json.dumps(
        value, sort_keys=True, separators=(",", ":"), ensure_ascii=False
    ).encode("utf-8")


def _utc(epoch: int) -> str:
    return datetime.datetime.fromtimestamp(
        epoch, datetime.timezone.utc
    ).strftime("%Y-%m-%dT%H:%M:%SZ")


def _validate_utc(value: str, field: str) -> None:
    try:
        datetime.datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ")
    except ValueError:
        raise SystemExit(f"{field} must be YYYY-MM-DDTHH:MM:SSZ")


def _validate_key_id(value: str) -> None:
    if not value or len(value) > 64:
        raise SystemExit("key_id must be a bounded key identifier")
    allowed = set(
        "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-:+/="
    )
    if any(character not in allowed for character in value):
        raise SystemExit("key_id must be a bounded key identifier")


def _commit_epoch() -> int:
    try:
        result = subprocess.run(
            ["git", "log", "-1", "--format=%ct"],
            cwd=ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            check=False,
        )
        return int(result.stdout.strip())
    except (ValueError, OSError):
        return 0


def _archive_bytes(binary: pathlib.Path, version: str, target: str) -> bytes:
    root = f"postquay-{version}-{target}"
    data = binary.read_bytes()
    buffer = io.BytesIO()
    with gzip.GzipFile(fileobj=buffer, mode="wb", mtime=0, filename="") as gzip_file:
        with tarfile.open(
            fileobj=gzip_file, mode="w", format=tarfile.USTAR_FORMAT
        ) as archive:
            directory = tarfile.TarInfo(root)
            directory.type = tarfile.DIRTYPE
            directory.mode = 0o755
            directory.uid = 0
            directory.gid = 0
            directory.uname = ""
            directory.gname = ""
            directory.mtime = 0
            archive.addfile(directory)

            executable = tarfile.TarInfo(f"{root}/postquay")
            executable.size = len(data)
            executable.mode = 0o755
            executable.uid = 0
            executable.gid = 0
            executable.uname = ""
            executable.gname = ""
            executable.mtime = 0
            archive.addfile(executable, io.BytesIO(data))
    return buffer.getvalue()


def _validate_target(target: str) -> None:
    if target not in SUPPORTED_TARGETS:
        raise SystemExit(
            f"unsupported target {target!r}; supported: {sorted(SUPPORTED_TARGETS)}"
        )


def _validate_version(version: str) -> None:
    if not version or len(version) > 64:
        raise SystemExit("version must be a bounded version word")
    allowed = set("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.+-")
    if any(character not in allowed for character in version):
        raise SystemExit("version must be a bounded version word")


def _build_binary(target: str, epoch: int) -> pathlib.Path:
    environment = os.environ.copy()
    environment["SOURCE_DATE_EPOCH"] = str(epoch)
    subprocess.run(
        ["cargo", "build", "--release", "--locked", "--target", target],
        cwd=ROOT,
        env=environment,
        check=True,
    )
    name = "postquay.exe" if "windows" in target else "postquay"
    path = ROOT / "target" / target / "release" / name
    if not path.is_file():
        raise SystemExit(f"cargo build did not produce {path}")
    return path


def _signing_key_id(signing_key: pathlib.Path) -> str:
    return _public_key_id(pathlib.Path(str(signing_key) + ".pub")) or "operator"


def _public_key_id(public_key: pathlib.Path) -> str | None:
    if public_key.is_file():
        result = subprocess.run(
            ["ssh-keygen", "-lf", str(public_key)],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            check=False,
        )
        fields = result.stdout.strip().split()
        if len(fields) >= 2 and fields[1].startswith("SHA256:"):
            return fields[1]
    return None


def _sign(signing_key: pathlib.Path, manifest_path: pathlib.Path) -> bytes:
    signing_key = signing_key.expanduser().resolve()
    if not signing_key.is_file():
        raise SystemExit(f"signing key {signing_key} is missing")
    if os.name == "posix":
        mode = signing_key.stat().st_mode & 0o777
        if mode & 0o077:
            raise SystemExit("signing key must be owner-only (0600)")
    # `ssh-keygen -Y sign` prompts before overwriting an existing signature and
    # returns success without writing when stdin is closed, which would leave a
    # stale signature from an earlier build. Remove it first so a rebuild signs
    # the current manifest bytes.
    signature_path = manifest_path.with_name(manifest_path.name + ".sig")
    if signature_path.exists():
        signature_path.unlink()
    result = subprocess.run(
        [
            "ssh-keygen",
            "-Y",
            "sign",
            "-f",
            str(signing_key),
            "-n",
            NAMESPACE,
            str(manifest_path),
        ],
        cwd=manifest_path.parent,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise SystemExit(f"ssh-keygen sign failed: {result.stderr.strip()}")
    signature_path = manifest_path.with_name(manifest_path.name + ".sig")
    if not signature_path.is_file():
        raise SystemExit("ssh-keygen did not write a signature")
    return signature_path.read_bytes()


def build_release(
    target: str,
    version: str,
    out: pathlib.Path | str,
    binary: pathlib.Path | str | None = None,
    signing_key: pathlib.Path | str | None = None,
    source_date_epoch: int | None = None,
    release_seq: int = 1,
    key_id: str | None = None,
    expires_at: str | None = None,
    notes: str = "",
    local_schema_min: int = DEFAULT_LOCAL_SCHEMA_MIN,
    local_schema_max: int = DEFAULT_LOCAL_SCHEMA_MAX,
    protocol_major: int = DEFAULT_PROTOCOL_MAJOR,
    channel: str = DEFAULT_CHANNEL,
) -> dict:
    """Build one archive, manifest and optional signature. No host is contacted."""
    _validate_target(target)
    _validate_version(version)
    if release_seq < 1:
        raise SystemExit("release_seq must be positive")
    if local_schema_min < 0 or local_schema_max < local_schema_min:
        raise SystemExit("local schema bounds are invalid")
    if protocol_major < 1:
        raise SystemExit("protocol_major must be positive")
    if channel != DEFAULT_CHANNEL:
        raise SystemExit("only the stable channel is supported")

    epoch = _commit_epoch() if source_date_epoch is None else int(source_date_epoch)
    if epoch < 0:
        raise SystemExit("source date epoch must not be negative")

    if binary is None:
        binary_path = _build_binary(target, epoch)
    else:
        binary_input = pathlib.Path(binary).expanduser()
        if binary_input.is_symlink() or not binary_input.is_file():
            raise SystemExit("--binary must be a regular file")
        binary_path = binary_input.resolve()
    if not binary_path.is_file():
        raise SystemExit(f"binary {binary_path} is missing")

    archive_name = f"postquay-{version}-{target}.tar.gz"
    archive_bytes = _archive_bytes(binary_path, version, target)
    size_bytes = len(archive_bytes)
    sha256 = hashlib.sha256(archive_bytes).hexdigest()
    created_at = _utc(epoch)
    if expires_at is None:
        expires_at = _utc(epoch + 90 * 86_400)
    _validate_utc(created_at, "created_at")
    _validate_utc(expires_at, "expires_at")
    if datetime.datetime.strptime(expires_at, "%Y-%m-%dT%H:%M:%SZ") <= (
        datetime.datetime.strptime(created_at, "%Y-%m-%dT%H:%M:%SZ")
    ):
        raise SystemExit("expires_at must be after created_at")

    signing_key_path = (
        pathlib.Path(signing_key).expanduser().resolve() if signing_key else None
    )
    if key_id is None:
        key_id = _signing_key_id(signing_key_path) if signing_key_path else "unkeyed"
    _validate_key_id(key_id)
    if len(notes) > 4096 or any(
        character.isprintable() is False and character not in "\n\t\r"
        for character in notes
    ):
        raise SystemExit("notes must be bounded printable text")

    manifest = {
        "format_version": 1,
        "release_seq": release_seq,
        "channel": channel,
        "version": version,
        "target": target,
        "archive": archive_name,
        "size_bytes": size_bytes,
        "sha256": sha256,
        "created_at": created_at,
        "expires_at": expires_at,
        "key_id": key_id,
        "local_schema_min": local_schema_min,
        "local_schema_max": local_schema_max,
        "protocol_major": protocol_major,
        "notes": notes,
    }
    manifest_bytes = canonical_json(manifest)

    out = pathlib.Path(out).expanduser().resolve()
    stable_dir = out / target / "stable"
    release_dir = out / target / "releases" / version
    for directory in (stable_dir, release_dir):
        directory.mkdir(parents=True, exist_ok=True)
        (directory / archive_name).write_bytes(archive_bytes)
        (directory / "manifest.json").write_bytes(manifest_bytes)
        (directory / "stable.json").write_bytes(manifest_bytes)
        if signing_key_path is not None:
            signature = _sign(signing_key_path, directory / "manifest.json")
            (directory / "manifest.json.sig").write_bytes(signature)
            (directory / "stable.json.sig").write_bytes(signature)

    return {
        "target": target,
        "version": version,
        "archive": str(stable_dir / archive_name),
        "manifest": str(stable_dir / "manifest.json"),
        "stable": str(stable_dir / "stable.json"),
        "release_dir": str(release_dir),
        "size_bytes": size_bytes,
        "sha256": sha256,
        "release_seq": release_seq,
        "key_id": key_id,
        "signed": signing_key_path is not None,
    }


def render_installer(
    base_url: str, public_key: pathlib.Path | str, key_id: str, out: pathlib.Path | str
) -> dict:
    """Write install.sh with the download address and public key pinned in it."""
    _validate_key_id(key_id)
    scheme, _, address = base_url.partition("://")
    if scheme not in ("https", "file") or not re.fullmatch(
        r"[A-Za-z0-9._~/:-]+[A-Za-z0-9]", address
    ):
        raise SystemExit("base_url must be a plain https or file URL")
    fields = pathlib.Path(public_key).read_text(encoding="utf-8").split()
    if len(fields) < 2 or fields[0] != "ssh-ed25519":
        raise SystemExit("the public key must be an ssh-ed25519 key")
    if not re.fullmatch(r"[A-Za-z0-9+/]+=*", fields[1]):
        raise SystemExit("the public key is invalid")
    script = (ROOT / "packaging" / "install.sh").read_text(encoding="utf-8")
    default = re.findall(r"(?m)^DEFAULT_BASE_URL=(.+)$", script)
    script, keys = re.subn(
        r"(?ms)^# OPERATOR KEY CEREMONY REQUIRED.*?^postquay-release-placeholder [^\n]*$",
        lambda _: f"{key_id} {fields[0]} {fields[1]}",
        script,
    )
    if len(default) != 1 or keys != 1:
        raise SystemExit("packaging/install.sh no longer has the expected markers")
    script = script.replace(default[0], base_url)
    path = pathlib.Path(out).expanduser().resolve()
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(script, encoding="utf-8")
    return {"installer": str(path), "base_url": base_url, "key_id": key_id}


def keygen(out: pathlib.Path | str) -> dict:
    """Write a disposable Ed25519 keypair outside the repository."""
    path = pathlib.Path(out).expanduser().resolve()
    if path == ROOT or ROOT in path.parents:
        raise SystemExit("refusing to write a signing key inside the repository")
    if path.exists() or pathlib.Path(str(path) + ".pub").exists():
        raise SystemExit(f"key already exists at {path}")
    path.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [
            "ssh-keygen",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "postquay-release",
            "-f",
            str(path),
        ],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if os.name == "posix":
        os.chmod(path, 0o600)
    return {"private_key": str(path), "public_key": str(path) + ".pub"}


def rotate(
    signing_key: pathlib.Path | str,
    out: pathlib.Path | str,
    rotation_seq: int,
    add_key: pathlib.Path | str | None = None,
    revoke: list[str] | None = None,
) -> dict:
    """Write a signed key rotation next to the stable release of every target.

    `signing_key` is a key that existing installs already trust. The new public
    key gets the same key ID that `build` gives to releases signed with it.
    """
    signing_key = pathlib.Path(signing_key).expanduser().resolve()
    if rotation_seq < 1:
        raise SystemExit("the rotation number starts at 1")
    revoke = list(revoke or [])
    add_keys = []
    if add_key is not None:
        add_key = pathlib.Path(add_key).expanduser()
        words = add_key.read_text(encoding="utf-8").split()
        if len(words) < 2 or words[0] != "ssh-ed25519":
            raise SystemExit(f"{add_key} is not an Ed25519 public key")
        key_id = _public_key_id(add_key)
        if not key_id:
            raise SystemExit(f"{add_key} cannot be read by ssh-keygen")
        add_keys.append(
            {
                "key_id": key_id,
                "algorithm": "ssh-ed25519",
                "public_key": " ".join(words[:2]),
            }
        )
    if not add_keys and not revoke:
        raise SystemExit("name a key to add with --add-key or one to stop with --revoke")
    for key_id in revoke:
        _validate_key_id(key_id)
    if any(entry["key_id"] in revoke for entry in add_keys):
        raise SystemExit("the same key cannot be added and stopped")
    content = canonical_json(
        {
            "format_version": 1,
            "rotation_seq": rotation_seq,
            "add_keys": add_keys,
            "revoke_keys": revoke,
        }
    )
    # Signed first: a file without its signature would stop every update.
    with tempfile.TemporaryDirectory() as temp:
        signed = pathlib.Path(temp) / "rotation.json"
        signed.write_bytes(content)
        signature = _sign(signing_key, signed)
    files = []
    for target in sorted(SUPPORTED_TARGETS):
        folder = pathlib.Path(out).expanduser() / target / DEFAULT_CHANNEL
        folder.mkdir(parents=True, exist_ok=True)
        path = folder / "rotation.json"
        path.write_bytes(content)
        path.with_name(path.name + ".sig").write_bytes(signature)
        files.append(str(path))
    return {"rotation": files, "added": add_keys, "revoked": revoke}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)

    build = commands.add_parser("build", help="build one reproducible archive")
    build.add_argument("--target", required=True)
    build.add_argument("--version", required=True)
    build.add_argument("--out", required=True)
    build.add_argument("--signing-key")
    build.add_argument("--source-date-epoch", type=int)
    build.add_argument("--binary")
    build.add_argument("--release-seq", type=int, default=1)
    build.add_argument("--key-id")
    build.add_argument("--expires-at")
    build.add_argument("--notes", default="")
    build.add_argument("--local-schema-min", type=int, default=DEFAULT_LOCAL_SCHEMA_MIN)
    build.add_argument("--local-schema-max", type=int, default=DEFAULT_LOCAL_SCHEMA_MAX)
    build.add_argument("--protocol-major", type=int, default=DEFAULT_PROTOCOL_MAJOR)
    build.add_argument("--channel", default=DEFAULT_CHANNEL)

    key = commands.add_parser("keygen", help="write a disposable operator keypair")
    key.add_argument("--out", required=True)

    rotation = commands.add_parser(
        "rotate", help="tell existing installs about a new signing key"
    )
    rotation.add_argument("--signing-key", required=True)
    rotation.add_argument("--add-key")
    rotation.add_argument("--revoke", action="append", default=[])
    rotation.add_argument("--rotation-seq", type=int, required=True)
    rotation.add_argument("--out", required=True)

    installer = commands.add_parser(
        "installer", help="write install.sh with a pinned address and public key"
    )
    installer.add_argument("--base-url", required=True)
    installer.add_argument("--public-key", required=True)
    installer.add_argument("--key-id", required=True)
    installer.add_argument("--out", required=True)

    arguments = parser.parse_args(argv)
    if arguments.command == "keygen":
        result = keygen(arguments.out)
    elif arguments.command == "rotate":
        result = rotate(
            arguments.signing_key,
            arguments.out,
            arguments.rotation_seq,
            add_key=arguments.add_key,
            revoke=arguments.revoke,
        )
    elif arguments.command == "installer":
        result = render_installer(
            arguments.base_url, arguments.public_key, arguments.key_id, arguments.out
        )
    else:
        result = build_release(
            target=arguments.target,
            version=arguments.version,
            out=arguments.out,
            binary=arguments.binary,
            signing_key=arguments.signing_key,
            source_date_epoch=arguments.source_date_epoch,
            release_seq=arguments.release_seq,
            key_id=arguments.key_id,
            expires_at=arguments.expires_at,
            notes=arguments.notes,
            local_schema_min=arguments.local_schema_min,
            local_schema_max=arguments.local_schema_max,
            protocol_major=arguments.protocol_major,
            channel=arguments.channel,
        )
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
