---
description: Review and integrate a prepared feature on the canonical sprint branch.
---

# /integrate-feature F-ID

Read `.claude/WORKFLOW.md` and the active sprint first. Substitute the actual IDs and owner in command examples.

Check the owner, feature branch, recorded base and handoff. Require the canonical tree to be clean. Inspect the complete diff and reject changes to shared ledgers on the worker branch. Squash the reviewed branch locally with `git merge --squash feature/F-ID`. Resolve overlap with the owner. Consume the temporary handoff from the staged result. Recheck branch interactions and /verify. Finish through /complete-feature using the reserved owner. Preserve the worker branch and worktree for recovery unless cleanup is explicitly authorised.
