# F-075, Offline replay, sync state and concurrent edits

## Scope

Make the write and queue intent atomic and expose clear sync, conflict and hold states on both devices. Depends on F-074, F-071.

## Design

Follow [Shared memory](../../docs/hld/18-task-memory-and-reviews.md#shared-memory). Use durable local queue intent only for explicitly project-scoped updates on a confirmed share. Write the task event and queue row in one journal transaction. Assign the stable operation before sending and authenticate again with the profile's current worker session. Hold stale generation, revoked membership, retired tasks and server regression. Preserve exact payload and operation on uncertain responses and settle with the original server receipt. Render Local only, Saved here · pending sync, Synced and Held with a reason.

Keep a cursor and scoped cache for approved remote task memory so a receiving device can resume while the origin is offline. Track its last confirmed sync, visibility fence and last available revision. Remote accepted order is canonical. Concurrent updates append. Brief updates compare the expected revision, keep the stale proposal and require explicit selection to reconcile. Test retries and recovery through the task view and CLI on the actual two-home fixture.

## Tests

Drop the response after server commit and verify replay settles the original operation after restart. Resume with the origin offline. Append concurrently and preserve both updates. Conflict on brief edits and resolve explicitly. Exercise archive, generation change, revocation and stale restore with queued updates. Use disposable fixtures and record actual platform or host coverage.

## Risks

Distinguish pending, synced and held from the receiving device's confirmed state. Retain drafts without silent republication after server regression.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
