# Current Sprint, S17

Branch: `sprint/s17`

## S17, Web/CLI-first fleets, role mobility and pre-send guardrails

Milestone: Multi-repo fleets

Goal: Retire the TUI in favour of the web app and CLI, simplify server and agent setup, add multi-repo project fleets with durable role leases and coordinator failover, and enforce pre-send secret and PHI guardrails before pilot traffic.

Exit: Start a server from the streamlined setup, onboard two disposable homes into one multi-repo project, hand over a role atomically across homes, prove coordinator offline detection and deputy failover, wake on topic/@mention messages while distinguishing active builds from stalls, and refuse a secret/ARN/PHI payload before send or storage.

Design: [docs/hld/19-fleet-coordination.md](../hld/19-fleet-coordination.md)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-084 | [plan](../../.claude/plans/F-084-design.md) | Retire TUI and Python preview with CLI and web parity | M | in-progress | codex | F-069, F-083 |
| F-085 | [plan](../../.claude/plans/F-085-design.md) | One-command server Docker/binary setup and harness onboarding | M | pending | - | F-084, F-068, F-079 |
| F-086 | [plan](../../.claude/plans/F-086-design.md) | Multi-repo project fleets and durable role leases | L | pending | - | F-085, F-064 |
| F-087 | [plan](../../.claude/plans/F-087-design.md) | Atomic cross-machine role handover and durable coordinator failover | L | pending | - | F-086, F-034 |
| F-088 | [plan](../../.claude/plans/F-088-design.md) | Universal wake-up bridge, active job telemetry and topic routing | M | pending | - | F-087, F-049 |
| F-089 | [plan](../../.claude/plans/F-089-design.md) | Pre-send security, secret, PHI and style guardrails | M | pending | - | F-086, F-028 |

Ready to start: none

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
