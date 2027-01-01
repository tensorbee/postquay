# F-087 · Atomic cross-machine role handover and durable coordinator failover

## Scope

Follow [Multi-repo project fleets, durable role leases and mobility](../../docs/hld/19-fleet-coordination.md#multi-repo-project-fleets-durable-role-leases-and-mobility) and the [F-087 checks](../../docs/hld/16-development-backlog.md#f-087-atomic-cross-machine-role-handover-and-durable-coordinator-failover). Deliver role and coordinator fencing, alerts and the minimal keyed lock lifecycle needed for failover. F-094 adds named pools and sequence allocation.

## Design

- Extend the schema-38 fleet tables in a forward migration. Store the unread cursor with the project and role, and key handover receipts by project, role, claimant device and operation ID. Compare the expected epoch and advance it in the same writer transaction that changes the role owner and records the handover receipt. Replays return the receipt for the original operation.
- Pin outbound role requests to the authenticated account and device, the project's role epoch and the server's restore epoch. Bind the workspace role to the existing local session grant through the binding ID. Have fleet waits check the server lease through their existing profile worker and retire the local grant when the server reports revocation. Keep channel membership and project-scoped lease ownership distinct so moving one role leaves the other roles on the old device available.
- Keep coordinator assignment and revision separately on the project. Evaluate missed heartbeat deadlines from the durable timestamp with the server clock. Transition once and append the offline alert in the same transaction. Require the active lease and revision for coordinator writes. Recover through a same-role restart, a human-authorized deputy promotion, or a deputy's explicit standby claim after the configured grace period when no build is active.
- Add minimal keyed lock acquire, list and reclaim commands. Store the holder role and epoch at acquisition. Derive `holder_offline` from that lease and preserve the exclusion until a project operator reclaims it with `--force --reason`. Record the actor, old holder and reason in the same transaction. Use outbound requests for every recovery path.

## Tests

Use two disposable homes to exercise lost-response receipt retry, concurrent handovers, exact unread continuity and old waiter revocation. Advance a directly injected unit-test clock or use an explicit normal TTL on loopback. Show exactly one offline event, continued spoke sends and lock acquisition, stale coordinator rejection, deputy promotion, standby denial and audited reclaim. Test restart and old backup recovery with a stale client. Run the full gate and document platform gaps.

## Risks

Ensure retry and failover cannot reuse a fence after restoration. End open grants on restore and require revalidation before effects. Roll back using the matching pre-migration backup after stopping clients and server. Keep host execution out of the protocol.

## Documentation

Document all three operator/agent-initiated recovery paths, audit and lock semantics, and revision and resume procedures.
