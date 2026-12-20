---
description: Review the integrated sprint, evidence and exit demonstration.
---

# /sprint-review [SNN]

Read `.claude/WORKFLOW.md` and the active sprint first. Substitute the actual IDs and owner in command examples.

Check scope against every F-ID in the active sprint. Inspect the full diff from the preceding sprint tag, verify data and interface compatibility, replay the sprint exit demonstration and run /verify. Look for interactions missed by feature tests. Record evidence, residual gaps and verdict at `.claude/reviews/SNN-sprint-pass-N.md`. Only an all-done, demonstrated sprint may be clean. Commit the review on the sprint branch when authorised. Run `python3 scripts/sprint_workflow.py close-preflight`. A clean result is ready for an explicit close.
