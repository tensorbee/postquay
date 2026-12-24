# Current Sprint, S07

Branch: `sprint/s07`

## S07, Channel lifecycle and remote removal

Milestone: Operations

Goal: Make local detach, reversible archive and irreversible purge distinct and recoverable.

Exit: Archive with a laptop offline, restore once, then purge a test channel and prove the laptop cannot recreate it.

Design: [docs/removal.md](../removal.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-039 | - | Local detach and membership management | S | pending | - | F-022, F-037 |
| F-040 | - | Archive, restore and generation fencing | M | pending | - | F-026, F-037 |
| F-041 | - | Resumable purge job | M | pending | - | F-030, F-040 |
| F-042 | - | Deletion records and backup reconciliation | M | pending | - | F-032, F-041 |
| F-043 | - | Lifecycle CLI and terminal | S | pending | - | F-039, F-042 |

Ready to start: F-039, F-040

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
