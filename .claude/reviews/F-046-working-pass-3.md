# F-046 working review, pass 3 (fix pass, DeepSeek)

Reviewed the uncommitted F-046 working tree on `sprint/s08` at HEAD `042d869` against `.claude/plans/F-046-design.md`, the S08 rulings S8-R1, S8-R6, S8-R7, S8-R8, S8-R10, S8-R11 and S8-R12, and the pass-2 review `.claude/reviews/F-046-working-pass-2.md`. Pass-1 work was kept. This pass fixes findings 1 and 2 and leaves `docs/sprints/as-built/S08/F-046.md` untouched (finding 3).

## Files changed in this pass

- `src/sync.rs` (retired-marker placeholder ingest, new unit test)
- `src/server/retention.rs` (retirement revision, unit-test assertion)
- `src/server/schema/014_retention_jobs.sql` (header comment only; table shape unchanged)
- `tests/sync.rs` (new real-server acceptance test and helpers)
- `tests/server_trim.rs` (retirement-revision assertion)
- `docs/system.md`, `docs/retention.md`, `docs/removal.md`, `docs/experience.md`, `docs/hld/16-development-backlog.md`, `README.md`

## Issues found and fixed

1. **Medium (pass 2, finding 1, S8-R8): a retired marker for a message the device never had became a live blank row.**
   `insert_message` now routes a retired marker to `insert_retired_placeholder`. When the message is absent locally it inserts a content-free placeholder with `evicted_at` set and `eviction_reason='server_retirement'` (the value local schema 13 reserved), `remote_seq` recorded, and no attachment row. `INSERT OR IGNORE` never overwrites an existing row, so a full local copy is left for F-047 to clear, and the sequence still advances. The `server_retirement` placeholder keeps `history retrieve` on the worker path, so a retired thread answers `content_unavailable` (exit 3) instead of `already_present`.
   Tests: `src/sync.rs::sync::tests::a_retired_marker_without_a_local_copy_becomes_a_placeholder` covers the events page and the snapshot page, the placeholder fields, the cursor advance, the absence of attachment rows, and that a later full-content page never overwrites it; `tests/sync.rs::acceptance::a_retired_marker_without_a_local_copy_becomes_a_placeholder` runs the real server and daemon: a device with no copy ingests the marker, the cursor reaches `idle` at a positive sequence, the row is a `server_retirement` placeholder, and `history retrieve` exits 3 with `content_unavailable` and leaves the placeholder intact.

2. **Medium (pass 2, finding 2): retirement rows carried the pre-trim revision, not the revision the job publishes.**
   `retire_thread` now records `job.retention_revision + 1`, matching the single revision bump in the completion transaction, so F-047's `after_revision=N` feed returns the retirements of the job that moved the channel from N to N+1. The 014 header states the meaning as a comment only; the table shape, keys, indexes and `trim_jobs.retention_revision` (the pre-trim revision the preview was issued from) are unchanged.
   Tests: `src/server/retention.rs::server::retention::tests::every_referencing_row_type_is_deleted_or_kept_with_scoped_triggers` asserts both retirement rows carry revision 1 for a job whose pre-trim revision is 0; `tests/server_trim.rs` asserts every `message_retirements` row carries the published revision (1) after a completed real-server trim.

3. **Documentation drift found in my own review.** `docs/system.md`, `docs/retention.md` and `docs/removal.md` still described the retirement row as carrying the "pre-trim retention revision"; all now state the published revision. The client-ingest sentences in `docs/system.md`, `docs/retention.md`, `docs/removal.md`, `docs/experience.md`, `docs/hld/16-development-backlog.md` and `README.md` now state that an absent local copy becomes a `server_retirement` placeholder, that no attachment row is invented, that an existing row is never overwritten, and that retrieval answers `content_unavailable`.

No further code defects were found in this pass.

## Acceptance trace (full diff)

- Invalidated stale preview: `trim_request` recomputes the digest, generation and revision and answers `stale_preview` with `expired`/`consumed`/`revision_changed`/`candidate_changed`; proven in `tests/server_trim.rs::stale_previews_and_a_second_job_are_refused`.
- Restart mid-batch: the stopped-server fixture seeds a `retiring` job and the restarted worker resumes from the checkpoint without a duplicate retirement or a second `history_retired` event; proven in `tests/server_trim.rs::a_restart_resumes_a_retiring_job_without_a_second_event`.
- Concurrent reply to a retired thread: `thread_retired` (409, exit 2) with nothing written, byte-identical replay settles from the surviving receipt, and a reused retired ID is `operation_conflict`; proven in `tests/server_messages.rs` and `tests/server_trim.rs`.
- Channel ID, members, roles and new work preserved: the trim touches only the job's threads; `tests/server_trim.rs` asserts the revision bump, the surviving receipts, events and channel identity, and new work remains publishable.
- Content-free records: `message_retirements`, `trim_items`, `trim_jobs`, audit rows, checkpoint and report carry IDs, integers, state words and timestamps only; no body, subject, name or path.
- Stale state, failed operations, crash recovery: per-batch rechecks of channel phase, operator standing and per-thread eligibility; a failed or cancelled job keeps its checkpoint and resumes; deletes are idempotent by message and thread ID; file work runs on the blocking pool after the writer commits.
- Redaction and unsupported platforms: the retired marker is content-free; the client placeholder carries IDs, attribution and timestamps only. No platform-gated hooks or clocks were added (R1, S8-R11). The new SQL is portable; both cross-target Clippy checks pass.

## Retests and evidence

Reviewed tree: `sprint/s08` HEAD `042d869` plus the uncommitted F-046 working tree.

- `cargo test --locked --bin postquay` — 943 passed, 0 failed.
- `cargo test --locked --test sync` — 4 passed, 0 failed (includes the new real-server placeholder test).
- `cargo test --locked --test server_trim` — 5 passed, 0 failed.
- `cargo fmt --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — exit 0.
- `python3 scripts/verify.py` — exit 0, 1284 passed, 0 failed.

## Platform limits

Linux native for every test; Windows x64 GNU and macOS ARM64 are strict cross-Clippy only. Native macOS and Windows acceptance remains F-065. All servers, issuers, credentials and messages in these tests are disposable and synthetic.

Verdict: clean
