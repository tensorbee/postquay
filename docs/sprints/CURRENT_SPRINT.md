# Current Sprint, S16

Branch: `sprint/s16`

## S16, Revision-linked review requests

Milestone: Verify a fix at its exact revision

Goal: Make requests, findings, re-review and verdict history easy to follow locally and across devices.

Exit: Request review at A, record a finding, fix at B and verify B in a new pass. Repeat across two disposable homes and a loopback server, with an unavailable commit and reconnect retry. Verify the review, recovery and export HTML examples.

Design: [docs/hld/18-task-memory-and-reviews.md](../hld/18-task-memory-and-reviews.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-080 | [plan](../../.claude/plans/F-080-design.md) | Request a review of a fixed Git revision | M | pending | - | F-071, F-075 |
| F-081 | [plan](../../.claude/plans/F-081-design.md) | Findings, verdicts and re-review | L | pending | - | F-080 |
| F-082 | [plan](../../.claude/plans/F-082-design.md) | Review queue and evidence export | M | pending | - | F-081 |
| F-083 | [plan](../../.claude/plans/F-083-design.md) | Local and cross-machine review pilot | M | pending | - | F-082, F-079 |

Ready to start: F-080

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
