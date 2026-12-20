---
description: Start a ready feature with a named owner and a focused test.
---

# /start-feature F-ID [owner]

Read `.claude/WORKFLOW.md` and the active sprint first. Substitute the actual IDs and owner in command examples.

Require a reviewed plan with any blocking decisions settled, the active sprint branch and an unclaimed ready row. Use the actual tool or agreed unique owner token. Run `python3 scripts/sprint_workflow.py start F-ID --owner OWNER` and check that both ledgers agree. Record the first reproducible failing case or baseline in scratch. Keep the ownership change visible to the integrator.
