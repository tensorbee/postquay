# F-070, Durable local task journal

## Scope

Resolve project and session from the binding and persist task events, brief state and idempotency receipt together in the existing journal. Depends on F-015, F-049.

## Design

Follow [Local task memory](../../docs/hld/18-task-memory-and-reviews.md#local-task-memory). Inspect journal.rs, service.rs, contract.rs and CLI routing on the integration base before implementation.

## Tests

Upgrade a disposable previous-schema home with existing data intact. Kill the daemon after acknowledgement and recover the task. Interrupt an in-flight write and check for atomic rollback. Replay the same operation and compare receipts, then refuse a changed payload and unrelated binding. Use disposable fixtures and record actual platform or host coverage.

## Risks

Choose the next migration on the integration base. Verify effective durability, restore boundaries, write limits and out-of-scope refusal before enabling capture.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
