# Current Sprint, S08

Branch: `sprint/s08`

## S08, Trim old messages locally and remotely

Milestone: Operations

Goal: Reclaim storage for one channel while preserving its membership and current work.

Exit: Trim only a laptop, then trim the server with another device offline. Reconnect and restore a backup without resurrecting deleted content.

Design: [docs/retention.md](../retention.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-044 | [plan](../../.claude/plans/F-044-design.md) | Retention eligibility and preview | M | done | - | F-027, F-033 |
| F-045 | [plan](../../.claude/plans/F-045-design.md) | Local cache trimming | M | pending | - | F-044 |
| F-046 | [plan](../../.claude/plans/F-046-design.md) | Authorised server history trim | M | pending | - | F-041, F-044 |
| F-047 | [plan](../../.claude/plans/F-047-design.md) | Offline and backup convergence | M | pending | - | F-042, F-045, F-046 |
| F-048 | [plan](../../.claude/plans/F-048-design.md) | Retention controls and automation | S | pending | - | F-043, F-047 |

Ready to start: F-045, F-046

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
