# Current Sprint, S15

Branch: `sprint/s15`

## S15, Seven-harness rollout

Milestone: One resume contract across seven harnesses

Goal: Make task discovery, save and resume usable across the supported harnesses.

Exit: Record per-harness local resume, explicit save, automatic capture where supported and manual fallback. Run a cross-device handoff using different harnesses and identify every unverified host or OS. Verify the per-host and MCP HTML instructions.

Design: [docs/hld/18-task-memory-and-reviews.md](../hld/18-task-memory-and-reviews.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-077 | [plan](../../.claude/plans/F-077-design.md) | Grok Build, Antigravity, OpenCode, Pi and Oh My Pi adapters | L | pending | - | F-072, F-050 |
| F-078 | [plan](../../.claude/plans/F-078-design.md) | Optional local MCP bridge | M | pending | - | F-072, F-074 |
| F-079 | [plan](../../.claude/plans/F-079-design.md) | Seven-host pilot and operator guide | L | pending | - | F-073, F-075, F-076, F-077, F-078 |

Ready to start: F-077, F-078

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
