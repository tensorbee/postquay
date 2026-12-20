---
description: Audit sprint ledgers and generated skills without changing story status.
---

# /sync-status

Read `.claude/WORKFLOW.md` and the active sprint first. Substitute the actual IDs and owner in command examples.

Run `python3 scripts/sprint_workflow.py check`, `python3 scripts/sync_agent_skills.py --check` and inspect status against Git, handoffs and completion evidence. Report mismatches by file and ID. If asked to repair derived drift, use the corresponding sync script, inspect the diff and rerun checks. Never infer completion from a commit subject or a green unit test.
