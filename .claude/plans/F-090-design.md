# F-090 · Project pinned decisions ledger

## Scope

Implement [pinned decisions](../../docs/hld/19-fleet-coordination.md#context-clear-continuity-decisions-runbook-checklist-briefings-and-full-mcp) and the [F-090 checks](../../docs/hld/16-development-backlog.md#f-090-project-pinned-decisions-ledger). Support project and channel decisions and an optional visible source thread.

## Design

Store immutable author, time, decision text, provenance and predecessor in an additive server migration. Derive active state from the absence of a successor. Insert and compare active state in one transaction. Use operation IDs and canonical digests for retry receipts.

Reuse authenticated fleet fencing and channel sessions. Resolve all subjects inside the tenant. Keep a channel decision and its provenance behind its original channel visibility boundary. Require visibility before allowing project-wide provenance and apply the same filter when listing it. Use current retirement barriers for source pointers.

Add CLI pin, supersede and active or historical listing commands. Return bounded results in durable order. Guard decision text before outbound transmission and again in the writer.

## Tests

Pin from a source thread, race supersessions, replay an operation and restart. Check one active ruling, preserved history and no access across project or channel boundaries. Exercise unsafe text refusal.

## Risks

Concurrent supersession must keep one active head. A provenance ID can disclose a private thread. Use the same visibility query for listings and briefings.

## Documentation

Document commands, source visibility, retry semantics and the additive migration.
