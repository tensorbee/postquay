---
description: Check a Postquay checkout and prepare the development environment.
---

# /bootstrap

Read `.claude/WORKFLOW.md` and the active sprint first. Substitute the actual IDs and owner in command examples.

Confirm the repository root, branch, active sprint and existing changes. Inspect the installed Rust toolchain, Cargo, rustfmt, Clippy and Python 3.10+. Prepare an isolated environment with Textual 7.5.0 for the reference tests. Do not install system services. Run `python3 scripts/verify.py` and report missing dependencies or failed checks. Show the first ready F-ID. Never start implementation from bootstrap.
