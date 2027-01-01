# Current Sprint, S18

Branch: `sprint/s18`

## S18, Context-clear continuity, decisions and full MCP

Milestone: Multi-repo fleets

Goal: Let any freshly cleared or rotated coding session across Claude Code, Codex and Antigravity inherit open questions, pinned rulings, deploy actions and handoff context in one command or MCP call.

Exit: Clear and rotate a session across two harnesses; `agent brief` and `agent mcp` return identical open `requires_response` items, active pinned decisions, pending deploy actions and the latest handoff note without copying prompts.

Design: [docs/hld/19-fleet-coordination.md](../hld/19-fleet-coordination.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-090 | [plan](../../.claude/plans/F-090-design.md) | Project pinned decisions ledger | M | done | - | F-086, F-088 |
| F-091 | [plan](../../.claude/plans/F-091-design.md) | Pending operational and deploy runbook checklist | S | pending | - | F-086, F-090 |
| F-092 | [plan](../../.claude/plans/F-092-design.md) | Deterministic role briefing and explicit session handoffs | M | pending | - | F-087, F-088, F-090, F-091, F-075 |
| F-093 | [plan](../../.claude/plans/F-093-design.md) | Full-surface local MCP server | L | pending | - | F-092, F-078 |

Ready to start: F-091

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
