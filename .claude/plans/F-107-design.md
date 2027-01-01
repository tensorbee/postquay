# F-107 · Chat with coordinator and request project status

## Scope

Add the dedicated operator conversation view and quick status request in the fleet project. See the [product design](../../docs/hld/20-everyday-collaboration.md#what-users-see).

## Design

Use the coordinator list and send APIs. Show saved, awaiting coordinator, acknowledged and replied from server evidence. Keep the draft and operation ID during uncertain delivery. Present a separate timestamped factual snapshot using existing fleet records.

## Tests

Test keyboard composition, narrow screens, author labels, redacted errors, offline send and rejoin, and retries with reused operation ID.

## Risks

A factual snapshot cannot appear as an agent reply. No server-side model calls or harness launch path.

## Documentation

Explain the operator conversation and observable delivery states.
