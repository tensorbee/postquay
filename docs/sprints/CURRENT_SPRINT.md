# Current Sprint, S02

Branch: `sprint/s02`

## S02, Native daemon and live terminal

Milestone: Local client

Goal: Replace sample data in the primary terminal with daemon snapshots across all three operating systems.

Exit: Closing the terminal keeps the daemon running. Reboot, reconnect and resize tests pass on Windows, macOS and Linux.

Design: [docs/experience.md](../experience.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-013 | - | OS-specific IPC and storage | M | pending | - | F-010 |
| F-014 | - | Service install and lifecycle | M | pending | - | F-013 |
| F-015 | - | Bind CLI sessions to approved projects | M | pending | - | F-011, F-013 |
| F-016 | - | Live channel list and thread browser | M | pending | - | F-012, F-015 |
| F-017 | - | Real onboarding and service controls | S | pending | - | F-014, F-016 |

Ready to start: F-013

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
