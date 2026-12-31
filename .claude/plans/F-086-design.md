# F-086 · Multi-repo project fleets and durable role leases

## Scope

Follow [Multi-repo project fleets, durable role leases and mobility](../../docs/hld/19-fleet-coordination.md#multi-repo-project-fleets-durable-role-leases-and-mobility) and the [F-086 checks](../../docs/hld/16-development-backlog.md#f-086-multi-repo-project-fleets-and-durable-role-leases). Deliver organisational projects, repo membership, durable roles and fleet inspection. Lease takeover and coordinator recovery are F-087.

## Design

- Add a forward SQLite migration via `src/server/migrate.rs` for projects, project memberships, project repositories, roles and leases. Use immutable IDs and project-scoped unique role names. Backfill each existing channel as a one-channel project without changing channel IDs, authors or memberships. Apply the same rule in existing single-channel creation.
- Authorize project routes through authenticated organisation and project membership. Channel membership remains an additional gate for channel data. Join a project role to a device only from that device's outbound request, with explicit scope checks. Record epoch, status, heartbeat, job summary, machine, harness/session, repo/worktree/branch/head and bounded display-only resume command. Refuse a competing device without authorised handover.
- Add project create and fleet CLI routes, connect F-085 onboarding to registration, and expose a member-scoped server read through the daemon. Cache the last successful scoped view in the local journal with an explicit stale indicator, isolating profiles and dropping invalidated grants. Treat repo paths and resume commands as display data. Do not spawn commands from metadata.

## Tests

Build two projects with overlapping role names in one synthetic organisation. Reject cross-project role, repo, binding and channel reads and writes. Verify distinct leases and machine details through daemon/server restarts, a previous-schema upgrade, fresh DB and backup/restore. Run race checks for first lease registration and the full gate. Record Linux/macOS coverage separately.

## Risks

Legacy channel rules and grants must survive migration and restored clients must not confuse channels by name. Restore the pre-migration backup for binary rollback according to the server recovery guide. Cached fleet output conveys its last refresh and is never authority for a write.

## Documentation

Document project creation, the single-channel mapping, local cache staleness, migration version and the difference between recorded resume text and an operator executing it locally.
