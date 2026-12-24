# F-034 working review, pass 3 (DeepSeek microscope, fix pass)

Reviewed: the working tree on `sprint/s06` over `70bc83f` — the F-034 implementation plus the fix pass for Claude's pass-2 findings. The tracked diff is 32 files (+1804/−58); the five new files are `src/server/schema/009_coordination.sql` (80 lines), `src/server/coordination.rs` (3252), `src/server/routes/coordination.rs` (429), `tests/server_coordination.rs` (951) and `tests/coordination.rs` (500). Schema 009 is uncommitted and was edited in place. `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already modified by other sprint work and are outside this story; this pass did not edit them, `SPRINT_PLAN.md`, `SPRINT_TRACKER.md`, `AS_BUILT.md`, `docs/sprints/as-built/` or `.claude/plans/`.

Fix-pass files: `src/server/schema/009_coordination.sql` (new `lease_fencing` column and backfill), `src/server/coordination.rs` (`next_fencing`, `extend_lease_for_session`, module doc, two new unit tests), `src/server/membership.rs` (explicit `lease_fencing = 0` on channel creation), `src/server/migrate.rs` (upgrade test asserts the backfilled counter), `docs/system.md`, `docs/coordination.md`, `docs/agents.md`, `README.md`, `docs/hld/16-development-backlog.md` (§ F-034 evidence).

Scope: both pass-2 findings, then a re-trace of every F-034 acceptance clause and S6-R1/R3/R6/R7, including stale state, concurrent writes, failed operations, crash recovery, redaction, no-admin-access and unsupported platforms across the full diff.

## Findings fixed in this pass

1. **Medium (pass 2, finding 1): coordinator fencing was computed from `MAX(fencing)` over `coordinator_leases`.** `src/server/schema/009_coordination.sql` now carries `lease_fencing INTEGER NOT NULL DEFAULT 0 CHECK(lease_fencing >= 0)` on `channel_coordinators`, backfilled to 0 for every channel (including archived ones) by migration 009. `src/server/coordination.rs::next_fencing` increments that counter with one `UPDATE … SET lease_fencing = lease_fencing + 1` in the caller's `BEGIN IMMEDIATE` transaction and returns the new value; a missing row is `Internal` rather than a silent fencing 1. `insert_lease_for_session` still calls it inside the same transaction as the lease insert, so a rollback undoes both and S08 retention or any later cleanup can delete old lease rows without reusing a number. `src/server/membership.rs` creates each channel's coordinator row with `lease_fencing = 0`. Test `server::coordination::tests::a_lease_fencing_number_is_never_reused_when_old_lease_rows_are_removed` requests the role (fencing 1), releases, deletes every `coordinator_leases` row for the channel, requests again and asserts fencing 2 and `lease_fencing = 2`. It failed before the fix (got fencing 1).

2. **Low (pass 2, finding 2): a heartbeat revived an expired role lease.** `src/server/coordination.rs::extend_lease_for_session` now first ends any active lease of the session whose `expires_at <= now` (`state = 'ended'`) and only extends a lease with `expires_at > now` to `last_seen + 300 s`. The exact window is a heartbeat at `last_seen + 300 s`: the session still reads stale rather than offline, so the heartbeat is accepted, while the lease has expired. The holder re-acquires through `POST .../coordination/lease`, which issues a new lease and fencing number. Test `server::coordination::tests::a_heartbeat_ends_an_expired_lease_instead_of_reviving_it` heartbeats at exactly `T0 + ROLE_LEASE_SECONDS`, asserts the old lease is `ended`, then acquires a fresh lease and asserts a different `lease_id` and fencing 2. It failed before the fix (state stayed `active`).

No other defect was found; nothing was reverted.

## Acceptance trace through the full diff (rechecked)

- **Server schema 009 and no local migration (S6-R1).** `channel_coordinators` (one nullable holder per channel, independent `revision >= 0`, `self_request` 0|1, durable `lease_fencing`, update attribution), `coordinator_leases` (session-bound, partial unique active lease, `active|ended|superseded`) and `notice_receipts` (event, recipient, revision, notice kind, delivered/acknowledged timestamps, FK to `events(channel_id, event_id)`). `SCHEMA_VERSION` 9; migration validates the version-9 objects, upgrades a real schema-8 database, backfills one vacant row per channel with revision 0, `self_request = 1` and `lease_fencing = 0`, leaves leases and receipts empty, refuses an incomplete current schema and proves a failed migration leaves 8. Server 010 stays unused and F-034 adds no local migration.
- **Revision independent of generation.** Every committed request, release and grant increments `revision` by one; a policy change never does. Unit tests cover monotonicity, independence from `channels.generation`, vacancy, `coordinator_held`, grant authority, `self_request`/`grant_required`, policy audit with unchanged revision and rollback on refusal.
- **Role lease (S6-R3).** `expires_at = agent_sessions.last_seen + 300 s`; the heartbeat extends a live lease in the same writer transaction and now ends an expired one instead of reviving it; session end, device/account ending and agent reassignment end leases. The read view derives the lease as null past `expires_at`; the next grant ends a stale lease before a new one. `POST .../coordination/lease` returns the same lease for the same session and 409 `coordinator_lease_conflict` for another session/device of the same agent; release must present `lease_id` and `fencing`.
- **Vacant request and policy (S6-R6).** With `self_request = 1` a vacant request commits immediately and races settle on the single writer and the revision; with 0 it is 403 `grant_required` before any write, and only an admin `grant` fills the role. `POST .../coordination/policy` is admin-only, audited as kind `policy` in `mutation_receipts` and never increments the revision.
- **One committed change and per-recipient receipts.** Each committed change appends one `coordinator_changed` event with `{revision, from_agent_id, to_agent_id}` and one receipt per active member (`stand_down` for the former holder, `activation` for the successor, `change` for the rest) in the same transaction; one content-free hint follows a non-replay commit.
- **Delivery marking (S6-R7).** The events handler checks on its read connection for the caller's undelivered receipt at or below `next_after_seq` and only then submits the short writer transaction; a page with none writes nothing. `tests/server_messages.rs` and the unit boundary test cover it.
- **Acknowledgement and the delayed-ack rule.** Acknowledging an old revision's receipt after a newer grant succeeds, updates only that receipt and never touches `channel_coordinators`; another agent's receipt is 403 `forbidden`; an unknown event or revision is the uniform 404; a voluntary release acknowledges the holder's own stand-down in the same transaction.
- **No admin access.** Request, release, lease and acknowledge never check the channel admin role; only `grant` and `policy` are admin-gated; the acceptance test proves the coordinator still gets 403 on an invitation, an admin member change, rename, assign and another requester's resolution.
- **Bounded read, privacy, portability.** The view is capped at 48 KiB and carries IDs, integers and state words only, never `effect_ref`; no notice text, body, name or token is logged. No new platform-specific code; the Linux-only acceptance helpers stay `cfg`-gated. No environment-gated test hook was added to the production binary (R1).
- **Fix-pass edge cases.** The counter update and lease insert share one transaction, so a crash or failed insert rolls both back and a fencing number is never consumed or reused. The heartbeat's two `UPDATE`s run in the heartbeat's existing `BEGIN IMMEDIATE` transaction. Ending an expired lease leaves the holder and revision untouched, so the read view shows the holder with a null lease and `can_release: false`, and the holder re-acquires through the lease route. An expired-lease takeover by another session of the same holder agent behaves as before (the expired lease is ended and a fresh lease is inserted); no live lease is ever shared by two sessions.

## Retests and evidence

Focused story tests (all on Linux native, Rust 1.x, `cargo test --locked`):
- `cargo test --locked --bin postquay -- server::coordination::tests::a_lease_fencing_number_is_never_reused_when_old_lease_rows_are_removed server::coordination::tests::a_heartbeat_ends_an_expired_lease_instead_of_reviving_it` — failed 2/2 before the fix (fencing 1 vs 2; state `active` vs `ended`); after the fix included in the run below.
- `cargo test --locked --bin postquay server::coordination` — 17 passed, 0 failed.
- `cargo test --locked --bin postquay server::migrate` — 35 passed, 0 failed (upgrade test now asserts `lease_fencing = 0`).
- `cargo test --locked --bin postquay server::routes::coordination` — 1 passed, 0 failed.
- `cargo test --locked --test server_coordination` — 3 passed, 0 failed.
- `cargo test --locked --test coordination` — 2 passed, 0 failed.
- `cargo test --locked --test server_messages` — 7 passed, 0 failed.
- `cargo test --locked --test backup` — 5 passed, 0 failed.

Regression and full gate:
- `cargo test --locked` — 964 passed, 0 failed, 0 ignored (38 result lines across 28 test targets).
- `cargo fmt --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — clean (exit 0).
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — clean (exit 0).
- `python3 scripts/verify.py` — exit 0; sprint and skills checks, Python tests, fmt, native Clippy, build, 964 Rust test runs and `git diff --check` all passed.

## Platform limits and known limits

- Linux native tests, including the real-server/real-daemon acceptance inside a disposable Secret Service, are the evidence here. macOS ARM64 and Windows x64 are strict cross Clippy only (both targets installed and clean); native coordination and lifecycle acceptance remains F-065.
- Proposals and consent, atomic work transfer and leave, live terminal coordinator views, local-channel coordination, archive clearing coordination and encryption are outside F-034 (F-035–F-038, S07, S4-R7).
- The server publishes one hint after a commit but does not retry a failed hint; the polling fallback recovers a dropped hint, as with F-025.
- Coordination state is not cached locally; every command reads the server and submits the revision it read, so a change in between is refused `stale_revision`.

Verdict: clean
