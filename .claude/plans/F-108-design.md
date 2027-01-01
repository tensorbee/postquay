# F-108 · Preview and send project instructions

## Scope

Keep a request to the coordinator in the conversation. Add a separate operator action for an instruction to selected roles or the project. See the [product design](../../docs/hld/20-everyday-collaboration.md#routing-and-authority).

## Design

Reuse F-098 authorised fanout and idempotent receipts. Show final text and resolved recipients in a read-only preview, then require an explicit confirm. Bind it to the selected scope, exact text, membership resolution, operation ID and expiry. Reject a changed audience before sending.

## Tests

Check preview has no side effects, changed text or membership requires a new preview, and retries return the original committed receipt. Reject proposals and received content as authority.

## Risks

Validate permissions, content policy and recipient resolution on confirmation. Receipt retries must not accept a changed command.

## Documentation

Explain the difference between asking the coordinator and publishing an instruction, with the controls for each.
