# Current Sprint, S19

Branch: `sprint/s19`

## S19, Multi-repo coordination registries and searchable audit trail

Milestone: Multi-repo fleets

Goal: Prevent cross-repo migration, story-key and file-edit collisions with server-enforced registries and make messages, decisions and lease history searchable and exportable.

Exit: Race two roles for disjoint SQL migration slots and story keys with strict unique winners, trigger a live touched-file overlap warning before PR conflict, trace a past decision with FTS5 search and export its thread to Markdown while keeping retired/purged content absent.

Design: [docs/hld/19-fleet-coordination.md](../hld/19-fleet-coordination.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-094 | [plan](../../.claude/plans/F-094-design.md) | Disjoint allocation locks and atomic sequence pools | L | pending | - | F-087, F-092 |
| F-095 | [plan](../../.claude/plans/F-095-design.md) | Touched-file sync registry and overlap warnings | M | pending | - | F-086, F-094 |
| F-096 | [plan](../../.claude/plans/F-096-design.md) | Searchable audit trail and Markdown export | M | pending | - | F-090, F-092, F-082 |

Ready to start: F-094, F-096

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
