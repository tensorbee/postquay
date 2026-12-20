---
description: Review a feature diff against its acceptance and recovery requirements.
---

# /microscope F-ID [--working|--completed]

Read `.claude/WORKFLOW.md` and the active sprint first. Substitute the actual IDs and owner in command examples.

Review the full story diff including newly added files. For completed work identify the actual story commits. Trace each acceptance check through code, tests and user-visible behaviour. Examine stale state, concurrent writes, failed operations and unsupported environments. Report findings with severity, file and line, reproducer and suggested fix. Write a numbered working review using the workflow verdict format. Fix and recheck actionable issues before recording a clean pass. Never replace an earlier review.
