# Current Sprint, S00

Branch: `sprint/s00`

## S00, Prototype and development setup

Milestone: Foundations

Goal: Record the existing product work and establish one shared backlog.

Exit: Run both offline previews and check the recorded evidence. Live services remain pending.

Design: [README.md](../../README.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-001 | - | Architecture and infrastructure design | M | done | - | - |
| F-002 | - | Product flows and agent protocol | M | done | - | F-001 |
| F-003 | - | Python terminal reference | S | done | - | F-002 |
| F-004 | - | Rust terminal prototype | M | done | - | F-002 |
| F-005 | - | Coordinator and takeover simulation | M | done | - | F-004 |
| F-006 | - | Portable agent instructions | S | done | - | F-002, F-005 |
| F-007 | - | Repository and sprint workflow | M | done | - | F-003, F-004, F-005, F-006 |

Ready to start: none

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
