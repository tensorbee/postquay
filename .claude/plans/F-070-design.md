# F-070, Durable local task journal

## Scope

Resolve project and session from the binding and persist task events, brief state and idempotency receipt together in the existing journal. Depends on F-015, F-049.

## Design

Follow [Local task memory](../../docs/hld/18-task-memory-and-reviews.md#local-task-memory). Route explicit create, append and pageable resume through the approved session in CLI, contract and service. Use the immutable bound channel ID as the local project scope. Store the task and its first event together in schema 23. Scope operation IDs by project and check the accepted payload and agent before returning the original receipt. Resume reads 16 events at a time with an exclusive sequence cursor. F-071 adds worktree reconciliation and brief conflicts.

## Tests

Upgrade a disposable previous-schema home with existing data intact. Kill the daemon after acknowledgement and recover the task. Interrupt an in-flight write and check for atomic rollback. Replay the same operation and compare receipts, then refuse a changed payload and unrelated binding. Use disposable fixtures and record actual platform or host coverage.

## Risks

Use the existing WAL writer and commit settings for process-crash recovery. Verify rollback uses a pre-upgrade snapshot for older readers. Keep capture and sharing outside this story.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
