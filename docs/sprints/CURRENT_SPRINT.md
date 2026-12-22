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
| F-023 | [plan](../../.claude/plans/F-023-design.md) | Atomic publish and durable receipts | M | done | - | F-012, F-020, F-064 |
| F-024 | [plan](../../.claude/plans/F-024-design.md) | Ordered catch-up and cursor repair | M | done | - | F-023 |
| F-025 | [plan](../../.claude/plans/F-025-design.md) | WebSocket hints and polling fallback | S | pending | - | F-022, F-024 |
| F-026 | [plan](../../.claude/plans/F-026-design.md) | Offline journal and uncertain sends | M | pending | - | F-023, F-024 |
| F-027 | [plan](../../.claude/plans/F-027-design.md) | End-to-end threaded conversations | M | pending | - | F-025, F-026 |

Ready to start: F-025, F-026

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
