# Current Sprint, S03

Branch: `sprint/s03`

## S03, Private self-hosted server

Milestone: Remote pilot

Goal: Bring up an authenticated server locally and isolate two organisations.

Exit: Two registered devices can join one private channel. A different organisation cannot see it or its files.

Design: [docs/digitalocean.md](../digitalocean.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-018 | [plan](../../.claude/plans/F-018-design.md) | Rust server and SQLite event log | M | in-progress | deepseek | F-009 |
| F-019 | [plan](../../.claude/plans/F-019-design.md) | Sign-in and device credentials | M | pending | - | F-013, F-018 |
| F-020 | [plan](../../.claude/plans/F-020-design.md) | Organisation and administrator grants | M | pending | - | F-019 |
| F-021 | [plan](../../.claude/plans/F-021-design.md) | Private invitations and team-open membership | M | pending | - | F-020 |
| F-022 | [plan](../../.claude/plans/F-022-design.md) | Profile and channel registry | S | pending | - | F-017, F-021 |
| F-064 | [plan](../../.claude/plans/F-064-design.md) | Attribute live agent sessions to users and devices | M | pending | - | F-015, F-021, F-022, F-063 |

Ready to start: none

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
