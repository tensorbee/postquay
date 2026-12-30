# Current Sprint, S13

Branch: `sprint/s13`

## S13, Local task memory and recovery

Milestone: Resume after an abrupt restart

Goal: Resume a task with another bound local agent without server setup.

Exit: In a disposable checkout, record a brief and decision, edit a file and kill the agent and daemon. Resume in another authorised harness, recover the saved context, find the edit through Git and identify the outstanding check. Verify the local setup and recovery HTML examples.

Design: [docs/hld/18-task-memory-and-reviews.md](../hld/18-task-memory-and-reviews.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-070 | [plan](../../.claude/plans/F-070-design.md) | Durable local task journal | M | pending | - | F-015, F-049 |
| F-071 | [plan](../../.claude/plans/F-071-design.md) | Resume and parallel worktree progress | M | pending | - | F-070 |
| F-072 | [plan](../../.claude/plans/F-072-design.md) | Incremental capture and Claude Code–Codex recovery | L | pending | - | F-071, F-050 |
| F-073 | [plan](../../.claude/plans/F-073-design.md) | Local controls, private preferences and recovery runbook | M | pending | - | F-071, F-072 |

Ready to start: F-070

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
