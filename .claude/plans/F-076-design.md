# F-076, Retention, deletion and backup for shared memory

## Scope

Apply revision-bound cleanup previews and existing deletion evidence to shared memory and update the HTML guides. Depends on F-074, F-075, F-047.

## Design

Follow [Shared memory](../../docs/hld/18-task-memory-and-reviews.md#shared-memory). Inspect local and server retention, backups, task UI and docs/guide on the integration base before implementation.

## Tests

Exercise active-task protection, stale previews, device-only eviction, retirement and purge. Restore a stale backup and prove retired content stays unavailable after replay. Show unconfirmed offline devices and follow the documented restore path. Use disposable fixtures and record actual platform or host coverage.

## Risks

Protect pending work and holds. Explain offline copies, exports, backups and the safe upgrade or rollback boundary.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
