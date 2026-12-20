---
description: Open the next sprint branch and regenerate the active ledger.
---

# /sync-sprint SNN

Read `.claude/WORKFLOW.md` and the active sprint first. Substitute the actual IDs and owner in command examples.

Require a clean main at the preceding annotated sprint tag and the next consecutive sprint from the plan. Confirm close-preflight. Create `sprint/sNN` from that tag. Run `python3 scripts/sprint_workflow.py advance SNN`, check the new goal, scope and ready queue, and run the ledger check. Commit only the transition changes on the new sprint branch. Do not start any story automatically.
