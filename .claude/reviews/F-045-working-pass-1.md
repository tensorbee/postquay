# F-045 working review, pass 1 (DeepSeek implementation review)

Reviewed: the working tree on `sprint/s08` against `.claude/plans/F-045-design.md`,
the binding S08 rulings (S8-R1, S8-R2, S8-R5, S8-R8, S8-R11 and S8-R12),
`docs/retention.md` § Decide what qualifies, § Preview and commit and
§ Synchronisation and recovery, `docs/removal.md` § Production procedure step 8,
`docs/system.md` § Durable records and § Publish and replay,
`docs/agents.md` § Operator workflow and § Portable command surface,
`docs/experience.md` § Day-to-day controls and § Terminal specification,
`docs/hld/16-development-backlog.md` § S08 F-045 and `README.md`.

Changed files (30 tracked modified plus 2 new):
- Local schema: `src/schema_013.sql` (new), `src/journal.rs`.
- Engine and local adapter: `src/retention.rs`.
- Client and service: `src/service.rs`, `src/sync.rs`, `src/attachments.rs`,
  `src/cli.rs`, `src/client/http.rs`, `src/workers.rs`, `src/tui.rs`,
  `src/ui.rs`.
- Server surface: `src/server/sync.rs`, `src/server/routes/channels.rs`
  (call-site updates in `src/server/coordination.rs` and
  `src/server/membership.rs`).
- Tests: `tests/local_trim.rs` (new), `tests/sync.rs`, `tests/service.rs`,
  `tests/cli.rs`, `tests/tui.rs`, `tests/server_retention.rs`,
  `tests/journal_schema.rs`, `tests/lifecycle_admin.rs`.
- Docs: `README.md`, `docs/agents.md`, `docs/experience.md`,
  `docs/hld/16-development-backlog.md`, `docs/removal.md`,
  `docs/retention.md`, `docs/system.md`.
- `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already
  modified by the sprint claim before this story and were not edited here.
  `docs/sprints/as-built/`, `AS_BUILT.md`, `SPRINT_PLAN.md`,
  `SPRINT_TRACKER.md` and `.claude/plans/` were not edited (integrator-owned);
  the as-built evidence note is left to the integrator.

Confirmed sound:
- **Ownership and migrations (S8-R1).** F-045 owns local schema 13 only.
  `src/schema_013.sql` adds `messages.remote_seq`, `messages.evicted_at`,
  `messages.eviction_reason`, `channels.retention_revision` and `local_trims`
  with `local_trims_by_channel`; `SCHEMA_VERSION` is 13, migrations 1–12 are
  untouched, and the server migration list stays at F-044's 013. Migration 13
  runs in one transaction, backfills `remote_seq` from the local
  `message_published` payload join (NULL for a row without an event), and a
  failed 13 leaves 12 intact (unit tests and `tests/journal_schema.rs`).
- **Whole-thread eviction.** One short transaction per thread clears `subject`,
  `body` and `manifest_digest`, sets `evicted_at`/`eviction_reason='local_trim'`,
  deletes the thread's attachment rows and keeps IDs, kind, timestamps,
  attribution labels, thread and parent links, events, receipts, the cursor and
  `sync_quarantine`. Cache and quarantine paths are scheduled on the file pool
  only after the row transaction commits; a path still referenced by a retained
  message is never scheduled. Attachment-only eviction resets a verified remote
  row to `remote` with no `cache_path`, `verified_at` or `error` and deletes only
  its file, so the message stays readable and the name/manifest stay.
- **Eligibility and only-copy refusals.** A local-only channel is `unsupported`
  (2), a purged channel `channel_purged` (3) and a revoked membership
  `membership_revoked` (5). The engine excludes evicted rows, spool files,
  queued/uncertain/held work and verified evidence cited by a local resolution or
  a `work_transferred`/handover payload (`handover_evidence`). Eligibility uses
  the ingested `message_published` event's server time (S8-R5); a message with
  no published event is never eligible.
- **Apply.** `history apply --preview` consumes one 15-minute in-memory local
  ticket, recomputes eligibility at the recorded cutoff and high-water mark in
  the recorded mode, compares the digest, and refuses `stale_preview` (6) for a
  missing, expired or changed ticket before any write. An empty preview is a
  no-op. It applies one thread per short transaction, records `pending` →
  `rows_done` → `completed` in `local_trims`, schedules file removal, and
  reports state, counts, `cache_bytes_remaining`, `sqlite_free_pages` and
  `wal_bytes` only; no body, subject, name, label or path is printed. It makes
  no worker request and keeps the 2 s local budget, including offline.
- **Files and restart.** `rows_done` commits before the file pool removes files;
  a restart sweeps any cache or quarantine file whose message row is missing or
  evicted and any file no retained message references. The main acceptance test
  now restarts after a real apply and asserts the placeholders, attachment rows,
  trim state and file removal persist without a re-download.
- **Normal sync (S8-R8).** `insert_message` is `INSERT OR IGNORE`, so catch-up,
  snapshot repair and rehydration never overwrite a placeholder's cleared
  content; it only fills a missing `remote_seq` with `COALESCE`. Each events and
  snapshot page updates `channels.retention_revision` monotonically. The repair
  test evicts a row first and asserts no re-download.
- **Explicit retrieval.** `history retrieve` uses the optional `thread_id` filter
  on the existing events route, which still enforces membership,
  `visible_from_seq` and the retained floor and answers 410
  `content_unavailable` (3) for an absent or retired thread. The worker reads at
  most 32 bounded filtered pages; the daemon rehydrates one thread in one journal
  transaction, restores content, clears the marker and re-inserts attachments as
  `remote` with the required `blob_id`. A never-evicted thread answers
  `already_present:true` with no write, and an offline profile is
  `remote_unavailable` (4).
- **Command surface and agent refusal (S8-R12).** `history apply` and
  `history retrieve` are routed with their exact spellings and IPC names
  (`history_apply`, `history_retrieve`); apply stays on the 2 s budget, retrieve
  joins the deferred 80 s budget, and every history command is refused inside an
  approved agent session with `operator_forbidden`. `content_unavailable` and
  `attachment_not_found` map to exit 3. The CLI and service tests assert the
  envelopes, exits and absence of paths/content.
- **Terminal.** `F` applies the local preview already in flight, or starts a
  fresh local preview and applies it once it returns. It renders the applied
  state, thread/message/attachment/file counts, reclaimed bytes, cache bytes
  remaining, SQLite free pages and WAL bytes, and never renders content; explicit
  retrieval stays a CLI action.

Issues found and fixed during review:
1. **Medium, fixed.** The terminal `F` handler could claim a *server* preview
   ticket for a local apply: while a server-scope preview was loading, `F` set
   the apply flag, and the server result then chained `HistoryApply` with the
   server ticket, which the local store does not hold. The handler now only sets
   the flag when the in-flight preview is local and otherwise shows a wait
   notice; the result handler also refuses to chain a non-local ticket and clears
   a stale flag. New unit test `f_never_applies_a_server_preview_ticket` covers
   both paths.
2. **Low, fixed.** The deferred retrieval reply did not recheck a purge or
   revocation that landed while the worker was fetching; it could write content
   back into a channel purged in the meantime. `history_channel_refusal` is now
   reused at request time and again before `rehydrate_thread`, so the reply
   fails `channel_purged`/`membership_revoked` without a write.
3. **Low, fixed.** `tests/local_trim.rs` still carried `DEBUG` `eprintln!` lines
   and a sleep loop from the implementation session. They are removed, and the
   main acceptance test now restarts the same home after the apply and asserts
   the cleared rows, attachment rows, trim state and absent cache file persist.
4. **Low, fixed.** Two `#[allow(dead_code)]` comments still claimed the apply
   path "arrives in F-045"; the attribute on `LocalHistoryPreview::expired` was
   removed and the store comment now describes the real API.

Retests (mine):
- `cargo test --locked --bin postquay` — 933 passed, 0 failed.
- `cargo test --locked --test local_trim` — 5 passed.
- `cargo test --locked --test tui` — 12 passed.
- `cargo test --locked --test service` — 30 passed.
- `cargo test --locked --test cli` — 12 passed.
- `cargo test --locked --test sync` — 3 passed (including the placeholder,
  rehydration and absent-thread acceptance tests).
- `cargo test --locked --test server_retention` — 6 passed.
- `cargo test --locked --test attachments` — 5 passed.
- `cargo test --locked --test journal_schema` — 2 passed.
- `cargo test --locked --test server_sync` — 2 passed.
- `cargo test --locked --test lifecycle_admin` — 1 passed.
- `cargo test --locked --test exit_s07` — 1 passed.
- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — exit 0.
- `python3 scripts/verify.py` — exit 0; 1264 passing test results, 0 failed,
  and `git diff --check`/`git diff --cached --check` clean.

Residual gaps, unchanged:
- The as-built evidence file under `docs/sprints/as-built/S08/` is
  integrator-owned and was not written here.
- F-046 owns server retirement, `thread_retired`, retirement records and the
  connected-copy reconciliation; F-047 owns retirement records/backups; F-048
  owns schedules and the unused `schedule` trigger. F-045 writes no server
  migration and never sets `attachment_trim` or `server_retirement`.
- The approved plan's phrase "intersects with the previewed set, skips stale
  candidates" is implemented as a whole-ticket `stale_preview` refusal on a
  digest mismatch. The preview stores only a digest (S8-R2), so an intersection
  would need the ID set; the refusal writes nothing and is the safer behaviour.
  The focused test covers a changed and a reused ticket; the 15-minute expiry is
  covered by the store unit test.
- A very large local trim could exceed the 2 s IPC budget. The daemon still
  completes the row transactions and schedules the files, and the startup sweep
  handles leftovers; F-048's scheduled batches can bound this.
- `already_present` means "the reply wrote nothing"; a thread that is only
  partially retired by F-046 can leave some placeholders, which is the honest
  result of the bounded filtered pages rather than a full rehydration.
- Native macOS and Windows retention, service and PTY acceptance is deferred to
  F-065; only strict cross-target Clippy ran here.

Verdict: clean
