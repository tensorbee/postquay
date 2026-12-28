#!/usr/bin/env python3
"""Local gate. Product and infrastructure tests never use a live network profile."""
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
WEB = ROOT / "web"


def web_changed_the_build():
    """Build the web app and compare it with the copy the server embeds."""
    before = {path: path.read_bytes() for path in sorted((WEB / "dist").rglob("*")) if path.is_file()}
    result = subprocess.run([shutil.which("npm"), "run", "build"], cwd=WEB)
    if result.returncode:
        return True
    after = {path: path.read_bytes() for path in sorted((WEB / "dist").rglob("*")) if path.is_file()}
    if after != before:
        print("web/dist did not match web/src; it is rebuilt now, so commit it", flush=True)
    return after != before


def check_web():
    """CI always runs these. Here they need Node and `npm ci` in web/."""
    if not (shutil.which("npm") and (WEB / "node_modules").is_dir()):
        print("! skipped the web app checks: run `npm ci` in web/ first", flush=True)
        return 0
    print("+ npm test (web)", flush=True)
    result = subprocess.run([shutil.which("npm"), "test"], cwd=WEB)
    if result.returncode:
        return result.returncode
    print("+ npm run build (web)", flush=True)
    return int(web_changed_the_build())


def left_out():
    """Say which tests cannot run here. They end early and count as passed."""
    tools = ("dbus-run-session", "gnome-keyring-daemon")
    if sys.platform == "linux" and not all(shutil.which(tool) for tool in tools):
        print(
            "NOT RUN: the tests that sign in to a server. They need "
            "dbus-run-session and gnome-keyring-daemon.",
            flush=True,
        )


def main():
    commands = [
        [sys.executable, "scripts/sprint_workflow.py", "check"],
        [sys.executable, "scripts/sync_agent_skills.py", "--check"],
        [sys.executable, "-m", "unittest", "discover", "-s", "scripts"],
        [sys.executable, "-m", "unittest", "discover", "-s", "tests"],
        ["cargo", "fmt", "--check"],
        ["cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings"],
        ["cargo", "build", "--locked"],
        ["cargo", "test", "--locked"],
        ["git", "diff", "--check"],
        ["git", "diff", "--cached", "--check"],
    ]
    for argv in commands:
        print("+", *argv, flush=True)
        result = subprocess.run(argv, cwd=ROOT)
        if result.returncode:
            return result.returncode
    code = check_web()
    left_out()
    return code


if __name__ == "__main__":
    sys.exit(main())
