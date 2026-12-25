# F-054 working review, pass 3 (DeepSeek, microscope on the working diff)

Reviewed: the uncommitted F-054 working diff on `sprint/s10`, pass-3 increment over the pass-2 working tree. Pass 3 changes `src/legacy/adapter.rs`, `src/legacy/protocol.rs`, `src/service.rs`, `tests/legacy_adapter.rs`, `docs/legacy-protocol.md`, `docs/system.md` and `docs/hld/16-development-backlog.md`; every pass-1 path is otherwise unchanged. `src/schema_017.sql` is still the only local migration (S10-R1); server 001-015 and local 001-016 are byte-identical and no server migration was added. Checked against `.claude/plans/F-054-design.md`, S10-O1, S10-R1, S10-R2, S10-R3, S10-R5, S10-R6, S10-R7 and S5-R3.

## Scope

Every finding in `.claude/reviews/F-054-working-pass-2.md`:

1. Ingest bypassed the F-028 spool bounds.
2. Copied spool files leaked on non-inserting outcomes and a waiting reply was recopied every poll.
3. An ID collision was absorbed silently.
4. A transient journal error dropped the message until restart.

Plus a full microscope pass over the ingest path for stale state, concurrent writes, failed operations, crash recovery, redaction and unsupported platforms.

## Issues found and fixed

- **Medium (pass-2 finding 1, spool bounds).** `verify_message` now builds the attachment subset and checks it against `spool::MAX_FILE_BYTES` (256 MiB), `spool::MAX_MESSAGE_FILES` (16) and `spool::MAX_MESSAGE_BYTES` (512 MiB) before a body is read or a byte is copied (`src/legacy/adapter.rs`, `check_attachment_bounds`). `protocol::parse_manifest` also refuses a manifest with more than the documented file count (`ATTACHMENTS_MAX + 2`) so a huge array is never buffered. The service reserves quota with `spool::reserve` on the service thread before any copy, using the same `spool_files` accounting as the local send path; the bytes are copied by `FilePool`. A refusal is reported in `last_error` (`attachment_too_large`, `attachment_quota_exceeded` or `malformed_manifest`) and copies nothing. `verify_message` no longer copies ingest bytes at all.
- **Medium (pass-2 finding 2, leaks and re-copy).** Ingest copies moved from the runtime to the file pool behind a `PendingIngest` state machine (`src/service.rs`). The runtime returns a verified record with the source `SourceInfo`; the service reserves quota, submits copies, and applies the message only when every copy matches its manifest size and digest. Every non-inserting outcome (reservation refusal, copy failure, digest mismatch, missing parent, journal error, duplicate, stop or detach) releases the reserved `spool_files` rows and their files on the file pool, so no copy leaks. A reply whose parent or thread root is not local is classified by `preflight_ingest` before any reservation, so it copies nothing. The runtime schedules re-verification with a growing, capped delay (`retry_delay`: poll interval doubled, capped at 60 s) and resets all waiting deadlines when a new peer message is ingested (`Command::Progress`).
- **Medium (pass-2 finding 3, silent ID collision).** `preflight_ingest` classifies an existing message ID as `Duplicate` only when a `legacy_ingest` row for that ID has the same manifest digest; otherwise it is `Conflict`. `apply_ingest` re-checks inside its `BEGIN IMMEDIATE` transaction and returns `legacy_conflict {reason:"id_collision"}` for a different digest. A conflict writes no ingest row, inserts no event, stages nothing and overwrites nothing. A duplicate inserts no second event and no attachment rows; the redundant reserved copy is released. The report is content-free: the status carries the code `legacy_conflict`, and the internal problem-event shape carries role and share-relative directory for verification problems.
- **Low (pass-2 finding 4, transient journal error).** An `Err` from `apply_ingest` now releases the reserved rows and calls `legacy.retry` with the same capped backoff, so the message is retried in this run instead of waiting for a restart.
- **Microscope addition (stop/detach race).** A pending ingest that finishes copying after `channel stop` or `legacy detach` checks `channel_running` and `is_attached`; if either is false it releases the bytes and drops the record. The message is re-scanned on the next start because the journal dedup map does not contain it, so nothing is committed into a channel that is no longer an attached, running legacy channel.
- **Microscope addition (bounded pending work).** `MAX_PENDING_LEGACY_INGESTS` (32) bounds the entries that can hold reserved spool rows; a full queue backs off and retries the rest. The file pool queue already refuses a submission with `service_busy`, which is released and retried.
- **Documentation drift.** `docs/legacy-protocol.md`, `docs/system.md` § Adapter boundary and the F-054 evidence in `docs/hld/16-development-backlog.md` now describe the per-file/per-message/scope bounds, quota reservation and release, collision rule, capped backoff and the copy-on-file-pool rule. No ledger status changed.

## Tests

The new tests were written against the pass-2 behaviour before the fix. On pass 2 the collision case leaves a `legacy_ingest` row and the waiting-reply case leaves a fresh spool copy on every poll; the quota and file-count cases copy bytes before refusing. All pass with the pass-3 code.

New unit tests in `src/legacy/adapter.rs`:

- `preflight_reports_an_id_collision_and_never_overwrites` — a local message with a peer ID and a different digest is `Conflict`; `apply_ingest` returns `legacy_conflict`/`id_collision`, leaves the local body unchanged and writes no ingest row.
- `preflight_treats_a_matching_ingest_row_as_a_duplicate` — a matching digest is `Duplicate`; `apply_ingest` returns `inserted:false` and keeps one ingest row.
- `a_different_manifest_digest_on_an_existing_message_is_a_conflict` — a mismatched existing digest is refused.
- `attachment_bounds_refuse_before_any_copy` — the F-028 per-file, per-message count and total-byte bounds are checked before a copy.
- `retry_delay_grows_and_is_capped` — the backoff doubles from the poll interval and caps at 60 s.
- `apply_ingest_stages_reserved_rows_and_references_them` — a reserved row is staged and referenced by `message_attachments`.

New unit test in `src/legacy/protocol.rs`:

- `rejects_a_manifest_with_more_files_than_the_documented_bound`.

New integration tests in `tests/legacy_adapter.rs` (cross-platform, synthetic temp share):

- `a_peer_manifest_over_the_documented_file_count_is_reported_and_skipped` — a 17-attachment manifest is reported (`malformed_manifest`), nothing is ingested and the spool stays empty.
- `a_peer_manifest_over_the_per_file_bound_is_reported_and_copies_nothing` — a manifest declaring a 256 MiB + 1 attachment is reported (`attachment_too_large`) before the file is read; nothing is ingested and the spool stays empty.
- `a_reply_waiting_for_its_parent_leaves_no_spool_copies_and_is_ingested_once` — the reply is backed off with no spool copy for several polls; when the parent arrives it is ingested once with exactly one copied attachment.
- `a_peer_message_id_colliding_with_a_local_message_is_reported_and_not_ingested` — the local message is unchanged, `last_error` is `legacy_conflict`, no ingest row is written.
- `a_peer_message_over_the_spool_scope_quota_is_reported_and_copies_nothing` — a seeded `spool_files` row consumes the 4 GiB scope quota; the peer message is reported (`attachment_quota_exceeded`) and nothing is copied.

## Retests and evidence

- `cargo fmt --check` — rc 0.
- `cargo clippy --locked --all-targets -- -D warnings` — rc 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — rc 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — rc 0.
- `rustup target list --installed` — both cross targets installed (`x86_64-pc-windows-gnu`, `aarch64-apple-darwin`).
- `cargo test --locked --bin postquay legacy::` — 46 passed, 0 failed (1,012 filtered).
- `cargo test --locked --test legacy_adapter` — 12 passed, 0 failed.
- `cargo test --locked --test service` — 33 passed, 0 failed.
- `cargo test --locked --test wake` — 8 passed, 0 failed.
- `cargo test --locked --test journal_schema` — 2 passed, 0 failed.
- `cargo test --locked --test cli` — 29 passed, 0 failed.
- `python3 scripts/verify.py` — rc 0; 1,499 passed, 0 failed.

## Platform limits

Linux is the only platform with native two-daemon interoperability evidence. Windows x64 and macOS ARM64 are strict cross Clippy only; native acceptance is deferred to F-065. Every share is a synthetic fixture under a disposable temp directory (S10-O1); no real Desktop/comms share, credential, keyring, identity provider or real agent message was read or sent. Every daemon or child a test starts is stopped by a drop guard (`ServiceGuard`), and no background job outlived the run. The adapter writes only inside its own role directory; no test writes to a peer role or the share root.

## Residual risks

- A stop or detach while a copy is in flight drops the record without applying; it is re-scanned on the next start. The bytes are released immediately, so the window is bounded by the copy duration.
- A manifest over the documented file count is reported as `malformed_manifest` rather than `attachment_quota_exceeded`; both are content-free problem reports and copy nothing.
- A crash between reservation and apply leaves pending spool rows and files that the startup sweep removes after the 300 s grace; the message is re-scanned because the dedup map is authoritative.
- The collision report stores the content-free code in `last_error`; the role and share-relative directory are carried by the runtime problem-event shape for verification problems, while the service-detected collision path deliberately keeps the status code-only.
- Native macOS and Windows ingest, lock and rename acceptance remains deferred to F-065.

Verdict: clean
