# F-076, Retention, deletion and backup for shared memory

## Scope

Apply revision-bound cleanup previews and existing deletion evidence to shared memory and update the HTML guides. Depends on F-074, F-075, F-047.

## Design

Follow [Shared memory](../../docs/hld/18-task-memory-and-reviews.md#shared-memory). Extend the operator preview and retention path to pin the affected task revision, pending and active state, and audience. Device eviction removes only an already recoverable copy. Authoritative remote retirement keeps the minimal content-free ordering, attribution and replay records and prevents the retired payload from being read or resurrected.

Use the independent deletion information in the server backup and restore path before any reads or replay. Exercise stale backup recovery and keep devices whose cleanup has not been confirmed identified by their last receipt. Update both HTML guides for shared recovery, held updates and deletion limits. Keep actual destructive tests inside a disposable loopback server.

Give shared tasks a reversible archive state and a separate retirement record. Archiving freezes shared writes and shows the task as read-only. Retirement needs an archived task, a matching generation and task state, a current preview and an authorised operator. Recheck channel status and its legal hold at commit. Give the confirmation an exact task label and scope. Protect pinned or unsettled local work during eviction. Keep a recoverable source available before evicting a cache.

Use the channel administrator and authenticated device for remote lifecycle mutations. The server writer applies a retirement and scrubs task content in one transaction. Preserve task and order identifiers, deletion time and receipt identity for replay. Store the deletion record independently of the task rows so a restore can apply it even when the task did not yet exist in the older snapshot. Keep the history boundary for reads and deletion notices. Clear task bodies and stop queued writes when a device observes retirement. Record only a device's confirmed cleanup, with older or offline devices shown as unconfirmed.

## Tests

Exercise active-task protection, stale previews, device-only eviction, retirement and purge. Restore a stale backup and prove retired content stays unavailable after replay. Show unconfirmed offline devices and follow the documented restore path. Use disposable fixtures and record actual platform or host coverage.

## Risks

Protect pending work and holds. Explain offline copies, exports, backups and the safe upgrade or rollback boundary.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
