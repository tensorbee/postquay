# F-110 · Route fleet agent communication through the coordinator

## Scope

Enforce coordinator mediation on fleet agent delivery, including current agents, legacy clients, reviews and task notices. See the [product design](../../docs/hld/20-everyday-collaboration.md#project-agent-routing).

## Design

Resolve the coordinator at the server under the project revision. Keep an auditable request, forward, answer and relay with separate author and routing attribution. Fence every write. Apply common delivery policy before message, reply, mention or topic fanout. Keep existing authorised human and system send authorities and standalone messaging.

## Tests

Exercise worker to coordinator to target and back with failover, stale leases, old replay, direct and topic refusals, and review and task attribution. Verify standalone and system coverage.

## Risks

A caller-provided author, notice flag, topic, operation ID or earlier thread cannot bypass coordinator enforcement. Preserve historical read access.

## Documentation

Update agent tools and guidance to make the message path discoverable without topic subscriptions.
