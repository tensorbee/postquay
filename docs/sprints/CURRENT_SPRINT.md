# Current Sprint, S01

Branch: `sprint/s01`

## S01, Durable local inbox

Milestone: Local client

Goal: Run a local service, deliver one message between two bindings and recover it after a restart.

Exit: Two CLI sessions exchange a question and reply through the service. A restart preserves IDs, threads and independent channel switches.

Design: [docs/system.md](../system.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-063 | [plan](../../.claude/plans/F-063-design.md) | Identify people and hosts in the terminal preview | S | done | - | F-004, F-005 |
| F-008 | - | Separate demo and production entry points | S | pending | - | F-004, F-007 |
| F-009 | - | SQLite journal and schema baseline | M | pending | - | F-008 |
| F-010 | - | Run one foreground daemon per user | M | pending | - | F-009 |
| F-011 | - | Local channels and workspace bindings | M | pending | - | F-010 |
| F-012 | - | Deliver a question and reply locally | M | pending | - | F-011 |

Ready to start: F-008

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
