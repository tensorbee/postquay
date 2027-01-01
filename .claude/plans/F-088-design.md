# F-088 · Universal wake-up bridge, active job telemetry and topic routing

## Scope

Follow [Universal wake-up bridge, active job telemetry and topic routing](../../docs/hld/19-fleet-coordination.md#universal-wake-up-bridge-active-job-telemetry-and-topic-routing) and the [F-088 checks](../../docs/hld/16-development-backlog.md#f-088-universal-wake-up-bridge-active-job-telemetry-and-topic-routing). Extend existing agent waits and messages while preserving legacy channel behavior.

## Design

- Extend the F-087 fleet branch of the agent wait loop. Poll through the existing outbound profile worker and keep the role epoch pinned to the approved local session. Track the heartbeat schedule separately from the polling and reconnect schedules. Emit one JSON result with exit 10 for a new actionable message, 11 for approval, 12 for coordinator offline, 13 for lease revoked, 4 for exhausted reachability and 0 for timeout. Preserve the existing single-channel wait contract.
- Make job start, progress and finish fenced role operations. Bind updates to the active job and bound its label and stage. Record job progress separately from the heartbeat so a long build with a live watcher remains visible, while a dead watcher and expired lease become stalled. Report the effective state in fleet inspection.
- Add project-scoped topic names, subscriptions and a durable audience per topic message. Resolve and validate mentions inside the same project. Store one ordered message and deduplicate the union of subscribers and mentioned roles. Preserve the F-087 default-channel cursor on upgrade, and persist topic acknowledgements per role so a daemon restart or handover cannot redeliver acknowledged items. Validate an acknowledgement against a delivery visible to the current role and epoch.
- Carry blocking, priority and the structured Git reference with the durable message. Keep alert and approval notices scoped to the participating role and project. Expose payloads through the CLI without introducing a server-to-agent connection.

## Tests

Exercise all wait outcomes and JSON on a synthetic loopback server, including reconnect, overlapping events and old epoch. Cover job progress versus a silent waiter, one topic post with multiple routes to the same role, project isolation, concurrent acks and no repeat after restart. Check parsing old JSON, prior SQLite format and local-only commands. Run full verification and report platform coverage separately.

## Risks

An acknowledged item must remain distinguishable from a delivery hint. Retry from the durable cursor and preserve ordinary outbox operation IDs. Reverse migrations by restoring the matching backup, with agent writes paused.

## Documentation

Document the exit code contract, job and topic commands, cursor semantics and fleet health indicators.
