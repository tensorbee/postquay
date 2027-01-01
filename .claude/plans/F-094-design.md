# F-094 · Disjoint allocation locks and atomic sequence pools

## Scope

Follow [allocation registries](../../docs/hld/19-fleet-coordination.md#multi-repo-coordination-registries-and-searchable-audit-trail) and the [F-094 checks](../../docs/hld/16-development-backlog.md#f-094-disjoint-allocation-locks-and-atomic-sequence-pools). Extend the S17 fenced lock and reclaim operations.

## Design

Reuse the durable project lock row, role fence and audited reclaim. Add named sequence pools with a monotonic counter and allocation receipts scoped to the project, pool, role and operation ID. Atomically allocate under the existing writer transaction. Record the issued value before responding and return it on a valid replay. Persist release and reclaim with the actor, role epoch and bounded reason.

## Tests

Race two disposable roles for one lock and for successive sequence values. Prove one lock holder, disjoint counts, correct conflict metadata, idempotent replay, and expiry followed by audited forced reclaim. Repeat across different tenant projects.

## Risks

Expired ownership messages can overtake a fresh lease. Fence all writes and provide explicit errors for mismatched operation replays and exhausted pools.

## Documentation

Document keyed locks, named pools, fencing, expiry and explicit recovery.
