---
description: Reserve a story and create an isolated branch for a worker.
---

# /claim-feature F-ID owner worktree-path

Read `.claude/WORKFLOW.md` and the active sprint first. Substitute the actual IDs and owner in command examples.

From the canonical clean sprint tree check that the candidate path and branch are unused, the design is agreed, and dependencies and file ownership permit independent work. Apply /start-feature for the worker owner. Commit only the claim and design paths, then run `git worktree add -b feature/F-ID WORKTREE HEAD`. Record owner, base commit and worktree. If setup fails, report the outstanding claim and recover deliberately. Never reuse a dirty directory or silently drop ownership.
