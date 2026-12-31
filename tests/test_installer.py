"""Syntax and safety checks for the F-061 POSIX installer.

These tests never contact a network. The full file:// mirror install is
exercised by `tests/installer.rs`; this module checks the shell syntax, the
absence of Bash-only constructs, the pinned-key marker and the documented
command surface.
"""

import os
import pathlib
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "packaging" / "install.sh"


def run(args, env=None):
    environment = os.environ.copy()
    environment.pop("POSTQUAY_HOME", None)
    if env:
        environment.update(env)
    return subprocess.run(
        ["sh", str(SCRIPT), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=environment,
        check=False,
    )


@unittest.skipIf(os.name != "posix", "the POSIX installer is Unix-only")
class InstallerScriptTests(unittest.TestCase):
    def test_sh_syntax(self):
        result = subprocess.run(
            ["sh", "-n", str(SCRIPT)], stdout=subprocess.PIPE, stderr=subprocess.PIPE
        )
        self.assertEqual(result.returncode, 0, result.stderr.decode())
        dash = shutil.which("dash")
        if dash:
            result = subprocess.run(
                [dash, "-n", str(SCRIPT)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            self.assertEqual(result.returncode, 0, result.stderr.decode())

    def test_shellcheck_when_installed(self):
        shellcheck = shutil.which("shellcheck")
        if not shellcheck:
            print("SKIPPED: shellcheck is not installed (recorded for S11-R7)")
            self.skipTest("shellcheck not installed")
        result = subprocess.run(
            [shellcheck, "-S", "warning", "-s", "sh", str(SCRIPT)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        self.assertEqual(
            result.returncode, 0, result.stdout.decode() + result.stderr.decode()
        )

    def test_the_perl_fallback_respects_the_update_lock(self):
        import fcntl

        perl = shutil.which("perl")
        if not perl:
            self.skipTest("Perl is unavailable")
        source = SCRIPT.read_text(encoding="utf-8")
        start = source.index("is_locked() {")
        end = source.index("# Validate every owned file", start)
        take_lock = "fail() { echo \"$1\"; exit \"$2\"; }\n" + source[start:end]
        with tempfile.TemporaryDirectory() as temp:
            folder = pathlib.Path(temp)
            tools = folder / "bin"
            tools.mkdir()
            (tools / "perl").symlink_to(perl)
            (tools / "mkdir").symlink_to(shutil.which("mkdir"))
            updates = folder / "updates"
            updates.mkdir()
            env = dict(os.environ, PATH=str(tools), INSTALL_ROOT=str(folder), UPDATE_LOCKED="0")
            args = ["/bin/sh", "-c", take_lock + "\ntake_update_lock"]
            with (updates / "update.lock").open("w") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                blocked = subprocess.run(args, env=env, capture_output=True, timeout=5)
                self.assertEqual((blocked.returncode, blocked.stdout), (6, b"update_in_progress\n"))
            available = subprocess.run(args, env=env, capture_output=True, timeout=5)
            self.assertEqual(available.returncode, 0, available.stderr)
            (tools / "perl").unlink()
            unavailable = subprocess.run(args, env=env, capture_output=True, timeout=5)
            self.assertEqual((unavailable.returncode, unavailable.stdout), (6, b"uninstall_conflict\n"))

    def test_no_bash_only_constructs(self):
        source = SCRIPT.read_text(encoding="utf-8")
        code = "\n".join(
            line for line in source.splitlines() if not line.lstrip().startswith("#")
        )
        for marker in (
            "[[",
            "]]",
            "pipefail",
            "read -p",
            "BASH_",
            "$'",
            "&>",
            ";;&",
            "=(",
            "<(",
            ">(",
        ):
            self.assertNotIn(marker, code, f"Bash-only construct {marker!r}")
        for keyword in ("local", "declare", "function"):
            self.assertIsNone(
                re.search(rf"(?m)^\s*{keyword}\s", code),
                f"Bash-only keyword {keyword!r}",
            )

    def test_pinned_key_block_and_verification_steps(self):
        source = SCRIPT.read_text(encoding="utf-8")
        self.assertIn("OPERATOR KEY CEREMONY REQUIRED", source)
        self.assertIn("allowed_signers", source)
        self.assertIn("ssh-keygen -Y verify", source)
        self.assertIn("sha256sum", source)
        self.assertIn("shasum -a 256", source)
        for code in (
            "release_unverified",
            "release_expired",
            "release_replay",
            "downgrade_refused",
            "unsupported_target",
            "confirmation_required",
            "version_unavailable",
            "install_conflict",
            "uninstall_conflict",
            "download_failed",
            "insufficient_storage",
        ):
            self.assertIn(code, source)
        for flag in ("--allow-downgrade", "--replace-trust"):
            self.assertIn(flag, source)

    def test_script_commands_exist_in_the_cli_help(self):
        source = SCRIPT.read_text(encoding="utf-8")
        cli = (ROOT / "src" / "cli.rs").read_text(encoding="utf-8")
        for verb, help_text in (
            ("--version", "postquay --version"),
            ("doctor", "postquay doctor"),
            ("uninstall", "postquay uninstall"),
        ):
            self.assertIn(verb, source)
            self.assertIn(help_text, cli)

    def test_no_powershell_installer(self):
        self.assertFalse((ROOT / "packaging" / "install.ps1").exists())

    def test_plain_http_and_unknown_schemes_are_refused(self):
        with tempfile.TemporaryDirectory() as temp:
            home = pathlib.Path(temp)
            for url in ("http://example.com", "ftp://example.com"):
                result = run(
                    ["--base-url", url, "--yes"],
                    env={"HOME": str(home)},
                )
                self.assertEqual(result.returncode, 2, result.stderr.decode())
                self.assertIn(b"invalid_request", result.stderr)
                self.assertFalse((home / ".local/share/postquay").exists())

    def test_help_is_available_without_detection(self):
        result = run(["--help"])
        self.assertEqual(result.returncode, 0, result.stderr.decode())
        self.assertIn(b"Usage: sh install.sh", result.stdout)

    def test_unsafe_flag_combinations_are_refused(self):
        with tempfile.TemporaryDirectory() as temp:
            home = pathlib.Path(temp)
            for args in (
                ["--dry-run", "--uninstall", "--yes"],
                ["--purge-data", "--yes"],
            ):
                result = run(args, env={"HOME": str(home)})
                self.assertEqual(result.returncode, 2, result.stderr.decode())
                self.assertIn(b"invalid_request", result.stderr)
                self.assertFalse((home / ".local/share/postquay").exists())

    def test_home_unset_requires_both_directories(self):
        with tempfile.TemporaryDirectory() as temp:
            result = run(
                ["--dir", f"{temp}/install", "--yes"],
                env={"HOME": ""},
            )
            self.assertEqual(result.returncode, 2, result.stderr.decode())
            self.assertIn(b"invalid_request", result.stderr)
            self.assertIn(b"--bin-dir", result.stderr)

    def test_shell_metacharacters_in_paths_are_refused(self):
        with tempfile.TemporaryDirectory() as temp:
            home = pathlib.Path(temp)
            for flag, value in (
                ("--dir", "$HOME/install"),
                ("--bin-dir", "`id`"),
                ("--dir", 'say "hello"'),
            ):
                result = run([flag, value, "--yes"], env={"HOME": str(home)})
                self.assertEqual(result.returncode, 2, result.stderr.decode())
                self.assertIn(b"invalid_request", result.stderr)
                self.assertFalse((home / ".local/share/postquay").exists())


if __name__ == "__main__":
    unittest.main()
