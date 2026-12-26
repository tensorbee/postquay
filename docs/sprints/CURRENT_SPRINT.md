# Current Sprint, S11

Branch: `sprint/s11`

## S11, Cross-platform production readiness

Milestone: Release

Goal: Package, test and recover the first release on all supported systems.

Exit: Demonstrate one-command URL installation, verified self-update, rollback and recovery on every supported target.

Design: [docs/delivery.md](../delivery.md) and [installation requirements](../installation.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-065 | [plan](../../.claude/plans/F-065-design.md) | Native macOS and Windows acceptance | L | in-progress | deepseek | F-014, F-015, F-016, F-017, F-052, F-056 |
| F-057 | [plan](../../.claude/plans/F-057-design.md) | Cross-platform packaging and upgrades | M | pending | - | F-014, F-049, F-065 |
| F-058 | [plan](../../.claude/plans/F-058-design.md) | Terminal accessibility and fault handling | S | done | - | F-038, F-048 |
| F-059 | [plan](../../.claude/plans/F-059-design.md) | Operational drills and diagnostic redaction | M | done | - | F-032, F-047, F-051 |
| F-061 | [plan](../../.claude/plans/F-061-design.md) | One-command installation from a stable URL | S | pending | - | F-057 |
| F-062 | [plan](../../.claude/plans/F-062-design.md) | Verified client self-update and rollback | M | pending | - | F-057, F-061 |
| F-060 | [plan](../../.claude/plans/F-060-design.md) | Release candidate and operator guide | M | pending | - | F-056, F-057, F-058, F-059, F-061, F-062 |

Ready to start: none

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
