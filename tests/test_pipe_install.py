"""`curl ... | sh` acceptance for the rendered installer.

A signed file:// mirror and a disposable key live in a temporary directory. The
installer is piped into `sh`, so its standard input is the script and any
question has to be asked on the controlling terminal. No network is used.
"""

import importlib.util
import os
import pathlib
import platform
import select
import signal
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("release_script", ROOT / "scripts/release.py")
release = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(release)

MACHINES = {"x86_64": "x86_64", "amd64": "x86_64", "arm64": "aarch64", "aarch64": "aarch64"}
SYSTEMS = {"Darwin": "apple-darwin", "Linux": "unknown-linux-gnu"}


def run_on_terminal(command, env, answers):
    """Run a command on its own terminal and answer each question once."""
    import pty

    pid, fd = pty.fork()
    if pid == 0:
        try:
            os.execvpe("sh", ["sh", "-c", command], env)
        except OSError:
            os._exit(127)
    output = b""
    asked = 0
    finished = False
    status = 0
    deadline = time.monotonic() + 30
    try:
        while time.monotonic() < deadline:
            if not select.select([fd], [], [], 0.1)[0]:
                continue
            try:
                data = os.read(fd, 65536)
            except OSError:
                finished = True
                break
            if not data:
                finished = True
                break
            output += data
            while output.count(b"[y/N]") > asked and asked < len(answers):
                os.write(fd, answers[asked].encode() + b"\n")
                asked += 1
    finally:
        try:
            os.close(fd)
        except OSError:
            pass
        if not finished:
            try:
                os.killpg(pid, signal.SIGKILL)
            except OSError:
                try:
                    os.kill(pid, signal.SIGKILL)
                except OSError:
                    pass
        try:
            _, status = os.waitpid(pid, 0)
        except ChildProcessError:
            pass
    return os.waitstatus_to_exitcode(status), output.decode(errors="replace")


@unittest.skipUnless(platform.system() in SYSTEMS, "needs a supported Unix")
class PipeInstallTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.temp = pathlib.Path(temp.name).resolve()
        self.home = self.temp / "home"
        self.home.mkdir()
        self.site = self.temp / "site"
        key = self.temp / "keys" / "key"
        release.keygen(key)
        binary = self.temp / "postquay-fake"
        binary.write_text("#!/bin/sh\necho postquay 9.9.9\n", encoding="utf-8")
        binary.chmod(0o755)
        release.build_release(
            target=f"{MACHINES[platform.machine().lower()]}-{SYSTEMS[platform.system()]}",
            version="9.9.9",
            out=self.site,
            binary=binary,
            signing_key=key,
            key_id="test-key",
            source_date_epoch=0,
            expires_at="2099-01-01T00:00:00Z",
        )
        self.installer = self.site / "install.sh"
        release.render_installer(
            f"file://{self.site}", str(key) + ".pub", "test-key", self.installer
        )
        self.command = self.home / ".local/bin/postquay"
        self.env = {
            "HOME": str(self.home),
            "PATH": os.environ["PATH"],
            "TERM": "dumb",
        }

    def test_rendered_installer_has_no_placeholder(self):
        text = self.installer.read_text(encoding="utf-8")
        self.assertNotIn("placeholder ssh-ed25519", text)
        self.assertNotIn("get.postquay.dev", text)
        self.assertIn(f"DEFAULT_BASE_URL=file://{self.site}\n", text)

    def test_banner_matches_the_client_and_needs_a_colour_terminal(self):
        art = (ROOT / "src" / "banner.txt").read_text(encoding="utf-8")
        self.assertIn(art, self.installer.read_text(encoding="utf-8"))
        env = {**self.env, "TERM": "xterm-256color"}
        command = f"cat '{self.installer}' | sh -s -- --yes --no-path"
        code, output = run_on_terminal(command, env, [])
        self.assertEqual(code, 0, output)
        self.assertIn("▄██▄", output)
        code, output = run_on_terminal(command, {**env, "NO_COLOR": "1"}, [])
        self.assertEqual(code, 0, output)
        self.assertNotIn("▄██▄", output)

    def test_piped_install_asks_on_the_terminal(self):
        code, output = run_on_terminal(f"cat '{self.installer}' | sh", self.env, ["y", "y"])
        self.assertEqual(code, 0, output)
        self.assertIn("Install Postquay 9.9.9", output)
        result = subprocess.run([self.command], capture_output=True, text=True, check=True)
        self.assertEqual(result.stdout, "postquay 9.9.9\n")
        self.assertIn(".local/bin", (self.home / ".profile").read_text(encoding="utf-8"))

    def test_piped_install_respects_no(self):
        code, output = run_on_terminal(f"cat '{self.installer}' | sh", self.env, ["n", "n"])
        self.assertEqual(code, 2, output)
        self.assertIn("confirmation_required", output)
        self.assertFalse(self.command.exists())

    def test_piped_install_without_a_terminal_needs_yes(self):
        for arguments, expected in (("", 2), ("-s -- --yes --no-path", 0)):
            result = subprocess.run(
                f"cat '{self.installer}' | sh {arguments}",
                shell=True,
                env=self.env,
                capture_output=True,
                text=True,
                start_new_session=True,
            )
            self.assertEqual(result.returncode, expected, result.stderr)
            self.assertEqual(self.command.exists(), expected == 0)

    def test_tampered_archive_is_refused(self):
        for archive in self.site.rglob("*.tar.gz"):
            data = bytearray(archive.read_bytes())
            data[-1] ^= 1
            archive.write_bytes(data)
        result = subprocess.run(
            f"cat '{self.installer}' | sh -s -- --yes",
            shell=True,
            env=self.env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 8, result.stderr)
        self.assertFalse(self.command.exists())


if __name__ == "__main__":
    sys.exit(unittest.main())
