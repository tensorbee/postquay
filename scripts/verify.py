#!/usr/bin/env python3
"""Local gate. Product and infrastructure tests never use a live network profile."""
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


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
    return 0


if __name__ == "__main__":
    sys.exit(main())
