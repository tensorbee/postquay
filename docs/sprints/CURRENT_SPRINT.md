# Current Sprint, S04

Branch: `sprint/s04`

## S04, Reliable remote messaging

Milestone: Remote pilot

Goal: Deliver durable messages between devices across intermittent networks.

Exit: Disconnect after commit and reconnect from two devices. Each sees the right thread exactly once in its inbox.

Design: [docs/system.md](../system.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-023 | - | Atomic publish and durable receipts | M | pending | - | F-012, F-020, F-064 |
| F-024 | - | Ordered catch-up and cursor repair | M | pending | - | F-023 |
| F-025 | - | WebSocket hints and polling fallback | S | pending | - | F-022, F-024 |
| F-026 | - | Offline journal and uncertain sends | M | pending | - | F-023, F-024 |
| F-027 | - | End-to-end threaded conversations | M | pending | - | F-025, F-026 |

Ready to start: F-023

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
