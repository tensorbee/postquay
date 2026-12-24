# F-042 working review, pass 3 (DeepSeek fix pass)

Reviewed: the working tree on `sprint/s07` over `4d3ed06` (F-041), after the
Claude microscope pass recorded in `.claude/reviews/F-042-working-pass-2.md`
(Verdict: changes requested). The pass fixes exactly the two findings there and
adds no migration and no new scope. Bindings: S7-R1, S7-R2 decisions 17 to 23,
S7-R6 to S7-R11, and `.claude/plans/F-042-design.md`.

Files touched in this fix pass:
- `src/backup.rs` — `DeletionSource`, required restore input, report field,
  contradiction refusal.
- `src/cli.rs` — `--no-independent-deletions` parsing, warning, help and long
  documentation.
- `src/server/routes/channels.rs` — tombstone route channel-membership check.
- `tests/backup.rs`, `tests/restore_regression.rs`, `tests/server_purge.rs`,
  `tests/cli.rs` — new and updated tests.
- Docs: `README.md`, `docs/agents.md`, `docs/digitalocean.md`,
  `docs/experience.md`, `docs/hld/16-development-backlog.md`, `docs/removal.md`,
  `docs/retention.md`, `docs/system.md`.

`docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` remain the
pre-existing sprint-claim edits. `docs/sprints/as-built/` and `.claude/plans/`
were not edited (integrator-owned). No commit was made.

## Scope

The story still delivers three agreeing parts: backup sets carrying purge
tombstones with `deletions_available:true`; restore reapplying deletion records
and exported revocations before the restored server serves reads; and a device
ahead of a restored server detecting the regression, quarantining unacknowledged
operations outside the sync queue and rebuilding without skipping new messages.
Local schema 12 only (S7-R1); server schema stays 12 from F-041.

## Findings and fixes

1. **Medium, fixed — a schema-12 restore without `--deletions` treated the set's
   own log as a clean history.** A set's `deletions.jsonl` is complete only up
   to the moment of the backup, so restoring a pre-purge set without the
   separately replicated log silently resurrected the purged channel. `restore`
   now takes an explicit `DeletionSource` (`src/backup.rs`):
   - `DeletionSource::Independent(path)` merges `--deletions PATH` and reports
     `deletions_independent:true`;
   - `DeletionSource::AcceptedUnverified` is the operator's typed
     `--no-independent-deletions`, reports `deletions_independent:false` and is
     printed as a fixed content-free warning by `backup_command`
     (`src/cli.rs`);
   - `None` refuses `deletions_unavailable` (exit 2) before the tree is renamed,
     so no serveable directory is produced.
   A set whose manifest says `deletions_available:false` (pre-S07) still requires
   `--deletions`; the explicit override cannot verify a log that was never
   exported. Supplying both flags is refused `invalid_backup_arguments` (exit 2)
   by `run_restore` before the set is read. The report adds
   `deletions_independent`; `deletions_available` keeps the set-level meaning.
   Tests: `tests/backup.rs` `restore_requires_an_independent_deletion_log_or_an_explicit_override`
   proves the no-flag refusal writes no target, the documented `--deletions` path
   restores and reports `deletions_independent:true` with no warning, the
   override restores and reports `deletions_independent:false` with a warning
   that carries no channel ID, name or body, and both flags are refused without
   a target; `src/backup.rs` unit tests
   `restore_requires_a_deletion_source_for_a_post_s07_set`,
   `the_explicit_override_never_claims_an_independent_deletion_log`,
   `restore_refuses_a_pre_s07_set_even_with_the_explicit_override` and
   `contradictory_deletion_flags_are_refused_before_reading_the_set`. Existing
   restore fixtures now supply `--deletions` (main round trip, schema-6 set) or
   the explicit override (plaintext default, encrypted round trip,
   `tests/restore_regression.rs`).

2. **Low, fixed — the tombstone route revealed private channels to non-members.**
   The live-channel branch answered 200 `present` to any active organisation
   member. It now joins `channel_memberships` and answers only an active channel
   member of the caller's account (`src/server/routes/channels.rs`); a non-member
   gets the same uniform 404 as another organisation or a revoked membership, so
   the route cannot reveal a private channel. The tombstone branch stays
   organisation-scoped because a purge deletes the memberships that would prove
   past access. Test: `tests/server_purge.rs`
   `tombstone_route_proves_purge_and_is_uniform_404_otherwise` adds a second
   organisation member who is not in the channel, proves 404 for the live
   channel and 200 `removed` after the purge. `tests/cli.rs` asserts `--help`
   lists `--no-independent-deletions`.

## Self-review traces

- **Acceptance clauses.** The pre-purge restore path is covered end to end by
  `tests/server_deletions.rs` (real purge, later backup, pre-purge restore with
  the post-purge log, readiness `deletions_applied`, absent channel/message/
  event/roster/file, same-name create with a fresh ID and no old invitation,
  cursor, pending item or membership) plus the new refusal/override test. The
  regression path is covered by `tests/restore_regression.rs` (head below the
  cursor, reused sequence delivered once) and the `sync`/`service`/`sync_quarantine`
  unit tests. Reused names are resolved by immutable ID.
- **Stale state and failed operations.** The deletion gate runs after every
  digest and log check but before the database is opened and before the rename;
  a refusal removes the temporary tree and leaves the target untouched (asserted).
  The both-flags refusal happens before the config or set is read. A lost or
  unreadable independent log is `deletions_invalid` (exit 2), never a partial
  target. Quarantine and event deletion stay in one `BEGIN IMMEDIATE`
  transaction from pass 1, unchanged here.
- **Concurrent writes.** The tombstone route reads through a WAL reader; a
  concurrent revocation can only turn a live `present` into the uniform 404,
  which the client holds as `membership_revoked` without destructive cleanup. A
  concurrent purge deletes the channel row and inserts the tombstone, so the
  route cannot answer `present` for a purged channel.
- **Crash recovery.** Startup reconciliation of `pending-deletions.jsonl` is
  unchanged and still runs after migrations and before readiness; a leftover row
  or file still fails startup with `deletions_invalid`. The explicit override
  still writes the set's records to the pending log, which the server applies
  idempotently.
- **Redaction.** The warning is fixed text; the error descriptions name flags
  only. Deletion records, the tombstone, readiness counts and quarantine listings
  keep IDs, integers, timestamps and state words. No path, body, subject, name or
  token is added.
- **Unsupported platforms.** No platform-specific code is added. Linux is
  exercised natively; macOS ARM64 and Windows x64 are strict cross Clippy only,
  with native acceptance deferred to F-065 (S7-R11 / R1: no clock override,
  environment hook or hidden flag).

## Retests (exact commands and results)

- `cargo fmt --check` — exit 0 (clean).
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — exit 0.
- `cargo test --locked` — exit 0; 1186 passed, 0 failed (887 unit tests in the
  binary). An earlier full-suite run hit one transient failure in
  `tests/server_purge.rs::legal_hold_and_second_approver_refuse_the_request_without_writing`
  (a 404 from the job-status poll while the suite ran in parallel); it passed in
  isolation and on the repeated full run, and is unrelated to this diff.
- Focused: `cargo test --locked --bin postquay -- backup::` 21 passed;
  `cargo test --locked --test backup` 7 passed;
  `cargo test --locked --test server_purge tombstone_route` 1 passed;
  `cargo test --locked --test restore_regression` 1 passed;
  `cargo test --locked --test cli help` 1 passed.
- `python3 scripts/verify.py` — exit 0 (ledger, skill drift, Python workflow and
  preview tests, `cargo fmt --check`, Clippy, build, 1186 tests, `git diff
  --check` all clean).

## Platform limits

Linux native for every test, including the real server purge, backup, restore and
the real-binary queue quarantine flows. macOS ARM64 and Windows x64 are strict
cross Clippy targets only; native macOS and Windows acceptance is deferred to
F-065. The off-host restore drill and physical-erasure claims remain operator-run
external gaps. The tombstone route deliberately does not require a channel
membership for the purge branch (S7-R6).

## Residual gaps, by design

S08 owns the retention policy for quarantined and purged local material; F-043
owns the final lifecycle CLI and terminal surface beyond `backup deletions`.

Verdict: clean
