# Current Sprint, S14

Branch: `sprint/s14`

## S14, Opt-in cross-machine task memory

Milestone: Resume while the origin device is offline

Goal: Share task memory explicitly and retrieve an authorised, confirmed version on another device.

Exit: Use two disposable homes and a loopback server. Resume a synced decision with the origin offline. Save an update on the offline origin, reconnect and verify ordered replay and deduplication. Verify the sharing, sync and recovery HTML examples.

Design: [docs/hld/18-task-memory-and-reviews.md](../hld/18-task-memory-and-reviews.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-074 | [plan](../../.claude/plans/F-074-design.md) | Authorised task publication and remote event storage | L | pending | - | F-070, F-073, F-066 |
| F-075 | [plan](../../.claude/plans/F-075-design.md) | Offline replay, sync state and concurrent edits | L | pending | - | F-074, F-071 |
| F-076 | [plan](../../.claude/plans/F-076-design.md) | Retention, deletion and backup for shared memory | L | pending | - | F-074, F-075, F-047 |

Ready to start: F-074

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
