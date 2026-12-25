# Current Sprint, S09

Branch: `sprint/s09`

## S09, Coding-host operations

Milestone: Agent integration

Goal: Give coding agents an end-to-end command surface and observable wake behaviour.

Exit: Complete the same question, response and handover with each supported host using a test channel.

Design: [docs/agents.md](../agents.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-049 | [plan](../../.claude/plans/F-049-design.md) | Versioned agent command contract | M | done | - | F-015, F-027, F-030, F-038 |
| F-050 | [plan](../../.claude/plans/F-050-design.md) | Install and update runtime skills | S | pending | - | F-006, F-049 |
| F-051 | [plan](../../.claude/plans/F-051-design.md) | Notifications and wake receipts | M | pending | - | F-025, F-049 |
| F-052 | [plan](../../.claude/plans/F-052-design.md) | Five-host compatibility pilot | M | pending | - | F-050, F-051 |

Ready to start: F-050, F-051

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
