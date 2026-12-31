# F-088 · Universal wake-up bridge, active job telemetry and topic routing

## Scope

Follow [Universal wake-up bridge, active job telemetry and topic routing](../../docs/hld/19-fleet-coordination.md#universal-wake-up-bridge-active-job-telemetry-and-topic-routing) and the [F-088 checks](../../docs/hld/16-development-backlog.md#f-088-universal-wake-up-bridge-active-job-telemetry-and-topic-routing). Extend existing agent waits and messages while preserving legacy channel behavior.

## Design

- Extend the existing agent CLI, IPC service, outbound WebSocket client and server stream/catch-up paths. Use hints to trigger authenticated durable reads, not as authoritative delivery. Heartbeat the current role lease while waiting, with bounded reconnect and an overall invocation deadline. Emit one JSON result with exit 10 for a new actionable message, 11 for approval, 12 for coordinator offline, 13 for lease revoked, 4 for exhausted reachability and 0 for timeout.
- Make job start/progress/finish fenced role operations. Bound summaries and update the heartbeat during valid progress. Keep job progress age separate from process reachability so a stale building label can't make an offline/stalled role look healthy. Expose effective state in fleet inspection.
- Extend existing channel messages with defaulted optional blocking, priority, mentions and structured Git metadata. Authorize topic subscriptions and mention targets in project scope. Persist a single ordered message, derive visibility through subscriptions and explicit mentions, and persist monotonically advancing per-role acknowledgement cursors. An ack must be scoped to an authorized, visible sequence and the active epoch.

## Tests

Exercise all wait outcomes and JSON on a synthetic loopback server, including reconnect, overlapping events and old epoch. Cover job progress versus a silent waiter, one topic post with multiple routes to the same role, project isolation, concurrent acks and no repeat after restart. Check parsing old JSON, prior SQLite format and local-only commands. Run full verification and report platform coverage separately.

## Risks

An acknowledged item must remain distinguishable from a delivery hint. Retry from the durable cursor and preserve ordinary outbox operation IDs. Reverse migrations by restoring the matching backup, with agent writes paused.

## Documentation

Document the exit code contract, job and topic commands, cursor semantics and fleet health indicators.
