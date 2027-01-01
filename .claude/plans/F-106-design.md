# F-106 · Durable coordinator conversation and handover

## Scope

Create a stable project conversation for permitted operators and the currently held coordinator function. See the [product design](../../docs/hld/20-everyday-collaboration.md#coordinator-conversation).

## Design

Use the existing operator identity and fenced role session on separate API paths. Commit each request, operation receipt and attribution atomically. Resolve delivery with current coordinator authority, retain unanswered work, distinguish explicit acknowledgement and committed reply. Bind cursor and write access to current project identity. Use the same retirement and expiration boundaries as existing delivery.

## Tests

Exercise offline save, retry after a dropped response, reconnect, promotion and rejection of the old writer. Cover operator membership, read-only permission, revocation, separate projects, retention and stale retry.

## Risks

Persist operation identity through content removal to avoid resurrecting an expired request. A successor can handle unresolved work only after an authorised change of holder.

## Documentation

Record the wire contract, exactly which actor can submit each operation, and acknowledgement semantics.
