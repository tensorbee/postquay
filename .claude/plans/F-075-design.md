# F-075, Offline replay, sync state and concurrent edits

## Scope

Make the write and queue intent atomic and expose clear sync, conflict and hold states on both devices. Depends on F-074, F-071.

## Design

Follow [Shared memory](../../docs/hld/18-task-memory-and-reviews.md#shared-memory). Inspect local outbox, sync workers, task event feed and TUI status on the integration base before implementation.

## Tests

Drop the response after server commit and verify replay settles the original operation after restart. Resume with the origin offline. Append concurrently and preserve both updates. Conflict on brief edits and resolve explicitly. Exercise archive, generation change, revocation and stale restore with queued updates. Use disposable fixtures and record actual platform or host coverage.

## Risks

Distinguish pending, synced and held from the receiving device's confirmed state. Retain drafts without silent republication after server regression.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
