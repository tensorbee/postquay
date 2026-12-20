---
description: Record evidence and complete a story or prepare an isolated handoff.
---

# /complete-feature F-ID [--prepare]

Read `.claude/WORKFLOW.md` and the active sprint first. Substitute the actual IDs and owner in command examples.

Confirm owner, acceptance evidence and a clean current /microscope pass. With --prepare, commit only worker-owned files, the review and a tracked `.claude/handoffs/F-ID-ready.md` describing base, changed paths, tests, remaining risks and documentation. Leave shared ledgers to the integrator.

For final completion write `docs/sprints/as-built/SNN/F-ID.md` following S00. Use the exact title, completion date, measured duration or "not measured", evidence paths and observed verification. Run `python3 scripts/sprint_workflow.py complete F-ID --owner OWNER`. Review the regenerated backlog, active sprint, tracker and completion index. Verify the settled changes. Commit the explicit feature paths and shared records on the sprint branch. Do not push.
