# Current Sprint, S05

Branch: `sprint/s05`

## S05, Files and operator pilot

Milestone: Remote pilot

Goal: Move large evidence packages safely and run the first isolated DigitalOcean pilot.

Exit: Resume a 150 MiB transfer over a broken link, verify bytes and restore a synthetic project on a replacement host.

Design: [docs/digitalocean.md](../digitalocean.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-028 | - | Bounded file spool and manifests | M | pending | - | F-023 |
| F-029 | - | Resumable attachment transport | M | pending | - | F-028 |
| F-030 | - | Evidence inspection and recovery | S | pending | - | F-027, F-029 |
| F-031 | - | DigitalOcean deployment package | M | pending | - | F-018, F-020 |
| F-032 | - | Off-host backup and restore drill | M | pending | - | F-029, F-031 |

Ready to start: F-028, F-031

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
