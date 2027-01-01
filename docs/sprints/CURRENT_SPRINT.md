# Current Sprint, S21

Branch: `sprint/s21`

## S21, Focused resume briefings

Milestone: Everyday collaboration

Goal: Give a returning agent the task, current decisions, unresolved work and applicable review evidence in one bounded briefing. Let the operator inspect the selection before enabling it at session startup.

Exit: Recover a task in a second harness after abrupt shutdown, surface a stale Git check and an unresolved review finding, and compare the focused and existing briefings on the same local and cross-machine fixtures. The flow works without a model API.

Design: [Focused briefings and research](../hld/20-everyday-collaboration.md#focused-resume-briefings)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-101 | [plan](../../.claude/plans/F-101-design.md) | Task- and revision-aware briefing selection | M | done | - | F-071, F-081, F-092 |
| F-102 | [plan](../../.claude/plans/F-102-design.md) | Explain and preview the selected briefing | M | pending | - | F-101, F-096 |
| F-103 | [plan](../../.claude/plans/F-103-design.md) | Opt-in briefing on supported harness startup | M | pending | - | F-072, F-093, F-102 |
| F-104 | [plan](../../.claude/plans/F-104-design.md) | Resume quality and recovery pilot | M | pending | - | F-079, F-100, F-103 |

Ready to start: F-102

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
