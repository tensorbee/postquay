# Current Sprint, S20

Branch: `sprint/s20`

## S20, Web operator cockpit, action approvals and GitHub PR/CI bridge

Milestone: Multi-repo fleets

Goal: Give operators one web control plane for multi-repo fleets, human approval gates for high-risk agent actions, optional outbound GitHub PR/CI notifications and a verified five-repo migration playbook.

Exit: An agent requests approval for a synthetic production infrastructure change and waits; the operator approves in the web app with re-authentication, waking the agent with a signed decision; the operator messages a role from the web cockpit; outbound PR/CI polling wakes the reviewer channel; and the five-repo synthetic fleet pilot passes.

Design: [docs/hld/19-fleet-coordination.md](../hld/19-fleet-coordination.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-097 | [plan](../../.claude/plans/F-097-design.md) | Generic human-in-the-loop action approval gates | L | pending | - | F-067, F-088, F-089 |
| F-098 | [plan](../../.claude/plans/F-098-design.md) | Web fleet cockpit and operator direct-send | L | pending | - | F-069, F-087, F-094, F-096, F-097 |
| F-099 | [plan](../../.claude/plans/F-099-design.md) | Optional GitHub PR and CI outbound event bridge | M | pending | - | F-088, F-098 |
| F-100 | [plan](../../.claude/plans/F-100-design.md) | Five-repo fleet pilot and migration playbook | M | pending | - | F-093, F-095, F-098, F-099 |

Ready to start: F-097

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
