# Current Sprint, S10

Branch: `sprint/s10`

## S10, Legacy migration and recovery

Milestone: Release

Goal: Migrate the OWNER and INFRA workflow without duplicating work.

Exit: Replay a synthetic legacy channel twice. Freeze, import the delta and roll back without modifying the source share.

Design: [docs/delivery.md](../delivery.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-053 | [plan](../../.claude/plans/F-053-design.md) | Read-only legacy inventory | S | in-progress | deepseek | F-028 |
| F-054 | [plan](../../.claude/plans/F-054-design.md) | Legacy share adapter | M | pending | - | F-012, F-053 |
| F-055 | [plan](../../.claude/plans/F-055-design.md) | Idempotent history import | M | pending | - | F-047, F-053 |
| F-056 | [plan](../../.claude/plans/F-056-design.md) | Cutover and rollback rehearsal | M | pending | - | F-052, F-054, F-055 |

Ready to start: none

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
