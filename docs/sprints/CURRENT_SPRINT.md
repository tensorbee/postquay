# Current Sprint, S06

Branch: `sprint/s06`

## S06, Safe work and role handover

Milestone: Coordination

Goal: Coordinate a team without tying task ownership to one coding session.

Exit: Transfer a task and coordinator role atomically. A delayed stand-down cannot revoke the replacement.

Design: [docs/coordination.md](../coordination.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-033 | [plan](../../.claude/plans/F-033-design.md) | Exclusive work claims | M | done | - | F-027 |
| F-034 | [plan](../../.claude/plans/F-034-design.md) | Optional channel coordinator | M | pending | - | F-021, F-033 |
| F-035 | [plan](../../.claude/plans/F-035-design.md) | Transfer proposals and consent | M | pending | - | F-033, F-034 |
| F-036 | [plan](../../.claude/plans/F-036-design.md) | Transfer work and selected duties together | M | pending | - | F-035 |
| F-037 | [plan](../../.claude/plans/F-037-design.md) | Leave, revoke and hand over | S | pending | - | F-036 |
| F-038 | [plan](../../.claude/plans/F-038-design.md) | Live coordination terminal | S | pending | - | F-037 |

Ready to start: F-034

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
