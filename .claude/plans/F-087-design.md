# F-087 · Atomic cross-machine role handover and durable coordinator failover

## Scope

Follow [Multi-repo project fleets, durable role leases and mobility](../../docs/hld/19-fleet-coordination.md#multi-repo-project-fleets-durable-role-leases-and-mobility) and the [F-087 checks](../../docs/hld/16-development-backlog.md#f-087-atomic-cross-machine-role-handover-and-durable-coordinator-failover). Deliver role and coordinator fencing, alerts and the minimal keyed lock lifecycle needed for failover. F-094 adds named pools and sequence allocation.

## Design

- In a server write transaction, validate the project's claimant, expected epoch and operation identity; increment the role lease epoch, replace its device/session grant, and append a content-free handover event and receipt. Keep unread cursor and briefing references keyed by immutable role ID so they move atomically with ownership. Check the epoch at read, ack, heartbeat, wake and all role write boundaries.
- Keep coordinator assignment and revision separately on the project. Detect expiry from the durable last heartbeat using the server clock, transition once and append the alert transactionally. Send only on client-initiated streams or requests. Require the current revision and live lease for privileged writes. Returning coordinators explicitly reclaim the role. Permit human-authorized deputy promotion and optional deputy claim after grace with no live build. No background takeover.
- Add minimal project keyed lock acquire/list/reclaim using the same server write transaction and immutable holder role and epoch. Derive `holder_offline` from the holder lease and keep the lock exclusion in force until an authorised `lock reclaim --force --reason`. Record actor, old holder and reason as audit data. Reuse existing channel-transfer and coordinator helpers where their scope matches, and the existing Web App human approval floor for promotion.

## Tests

Use two disposable homes to exercise lost-response receipt retry, concurrent handovers, exact unread continuity and old waiter revocation. Advance a directly injected unit-test clock or use an explicit normal TTL on loopback. Show exactly one offline event, continued spoke sends and lock acquisition, stale coordinator rejection, deputy promotion, standby denial and audited reclaim. Test restart and old backup recovery with a stale client. Run the full gate and document platform gaps.

## Risks

Ensure retry and failover cannot reuse a fence after restoration. End open grants on restore and require revalidation before effects. Roll back using the matching pre-migration backup after stopping clients and server. Keep host execution out of the protocol.

## Documentation

Document all three operator/agent-initiated recovery paths, audit and lock semantics, and revision and resume procedures.
