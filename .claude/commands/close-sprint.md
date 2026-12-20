---
description: Close a reviewed sprint locally and optionally open its successor.
---

# /close-sprint SNN [--next SMM]

Read `.claude/WORKFLOW.md` and the active sprint first. Substitute the actual IDs and owner in command examples.

Require explicit invocation, matching current sprint and branch, clean working tree, clean review covering the actual code, passing /verify and `python3 scripts/sprint_workflow.py close-preflight`. Check main is an ancestor and the target tag and next branch are unused. Stop on divergent or ambiguous history. Switch to main, merge the reviewed sprint with --no-ff and a sprint-specific message, then create an annotated lowercase tag sNN on the merge. Check the result. If --next was supplied, use /sync-sprint SMM. If a previous attempt stopped partway, inspect the commits and tag before resuming. Push only with explicit publication instructions and a verified remote. Never deploy or cut over users here.
