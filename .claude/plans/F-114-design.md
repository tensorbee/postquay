# F-114 · Improve chat, review and approval interactions

## Scope

Improve scope, evidence and recovery in chat, review and approval journeys. See the [product design](../../docs/hld/21-product-usability.md#project-navigation-and-everyday-work).

## Design

Keep the operator’s draft tied to the project, retain an uncertain send operation ID, show receipt transitions and identify the actual reply author. Put review verdict beside the complete revision and display the action or audience through confirmation and cancellation.

## Tests

Test two projects, uncertain retry, coordinator failover, a stale revision, an unavailable approval and safe cancel from keyboard.

## Risks

Free text and positive delivery status confer no authority. Keep project, actor and revision bindings intact.

## Documentation

Update guide explanations of chat state, evidence and explicit confirmation.
