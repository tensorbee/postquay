# F-055 working pass 1 review

Owner: deepseek. Branch: `sprint/s10`. Scope: idempotent legacy history import
(local migration 18, `postquay legacy import`), docs and tests.

## What changed

- `src/schema_018.sql`: `legacy_import_batches` (one bounded run, content-free
  counts, cumulative ordered digest, `has_more`, `last_error`) and
  `legacy_import_messages` (original ID, thread, parent, sender role, legacy
  timestamp, legacy manifest digest and exact manifest bytes, batch). The
  provenance row `RESTRICT`s its batch; `manifest_json` is bounded to 64 KiB.
- `src/journal.rs`: `SCHEMA_VERSION = 18`, the 18 migration entry, table,
  column and index validation, table count 26, and unit tests for 17→18 and a
  failed 18 leaving 17 intact.
- `src/legacy/import.rs`: read-only canonical preflight (descriptor, message
  shape, root rule, kind/size bounds, every manifest and file digest), the
  parent-first plan, the cumulative ordered digest, per-role state reports,
  content-free report, `abandon_running_batches`, `running_batch`,
  `insert_batch`, `finish_batch` and `commit_chunk` (one `BEGIN IMMEDIATE`
  transaction per chunk; skip present rows, honour evictions, refuse a changed
  digest, stage verified spool rows, one `message_published` event per message).
- `src/legacy/mod.rs`, `src/legacy/adapter.rs`: expose the module and the
  membership helper the chunk commit needs.
- `src/service.rs`: `legacy_import` dispatch with the isolation checks (remote,
  running, queued/uncertain/held/pending publish), the preflight, the `running`
  batch row, the deferred `PendingImport` (reserve → file-pool copy → verify →
  commit → next chunk), the 75 s daemon budget and the deferred client timeout,
  the start-time abandonment of interrupted batches, and the `legacy_import`
  client call.
- `src/domain.rs`, `src/cli.rs`: `legacy_manifest_mismatch` (exit 8), the
  `legacy import` route, `--dry-run` flag, help text and exit mapping.
- Tests: `tests/legacy_import.rs` (7 acceptance tests), `tests/journal_schema.rs`
  (17→18, failed-18, incomplete-18), `tests/cli.rs` (help and import route
  spellings/refusals).
- Docs: `README.md`, `docs/legacy-protocol.md`, `docs/delivery.md`,
  `docs/system.md`, `docs/retention.md`, `docs/removal.md` and the F-055
  evidence in `docs/hld/16-development-backlog.md`.

## Acceptance evidence

`tests/legacy_import.rs` builds a synthetic share with three roots, seven
replies, one resolution, one status, two attachments, a broken chain and an
incomplete `state.json` with one unknown processed ID, then:

- imports twice: 10 inserted, two verified attachments, preserved IDs and
  legacy timestamps, `OWNER`/`INFRA` provenance with every other actor column
  `legacy`, one `message_published` event per message at sequences 1..10, one
  batch row, zero wake/outbox/held/claim rows, the channel still stopped; the
  second run inserts nothing, writes no batch row and reports the same ordered
  digest;
- proves the share's entry set, sizes, modes and mtimes are identical before
  and after the dry run and both imports (S10-R3);
- proves `--dry-run` writes nothing (no batch, membership, message, event or
  spool file) and reports the same digest as a real run;
- refuses a tampered body with `legacy_manifest_mismatch` (exit 8) before any
  write;
- honours a seeded retirement placeholder (empty content, no re-created
  attachment rows, `honoured_retirements`) and refuses a changed body under the
  same ID with `legacy_conflict {reason:"content_changed"}` (exit 6) without
  overwriting;
- refuses a profile, running, held-draft and pending-publish channel with
  `legacy_not_isolated` and the right reason/counts, and imports a frozen
  channel with a `held` publish;
- refuses missing, duplicate and unknown role maps with
  `legacy_role_map_conflict`;
- skips a broken chain, then imports the parent and the reply once the parent
  arrives, root first;
- imports 500 of 505 messages with `has_more`, then the remaining 5 with
  `skipped:500`, every reply after its root and sequences contiguous 1..505.

`tests/journal_schema.rs` proves the schema-1 fixture upgrades to 18, the two
tables, columns, CHECK constraints and index survive restarts, and a failed or
incomplete 18 is refused without migrating. `tests/cli.rs` covers the exact
spellings, `--dry-run`, `--json`, the unsupported shapes and the exit mapping.

## Deviation from the plan

The plan's retirement test says "pre-evict one message and one attachment with a
local trim". A purely local channel is deliberately not eligible for a local
trim: F-045's `local_only_history` barrier protects every thread on a channel
with `remote_channel_id IS NULL`, and an import target is exactly such a
channel (a remote channel is refused `legacy_not_isolated`). The test therefore
seeds the retirement record exactly as a local trim leaves it — an evicted
placeholder with empty `subject`/`body` and no attachment rows — and proves the
import honours it. This is the same `evicted_at`/`eviction_reason` record S08
writes; no new behaviour is assumed.

## Checks

- `cargo fmt --check`: clean.
- Native Clippy `--all-targets -D warnings`: clean.
- `cargo test --locked --test legacy_import`: 7 passed.
- `cargo test --locked --test journal_schema`: 2 passed.
- `cargo test --locked --test cli legacy`: 4 passed.
- `src/legacy/import.rs` unit tests: 7 passed.
- `python3 scripts/verify.py`: exit 0; 1,516 Rust tests passed, 0 failed,
  plus the script and Python unit tests.
- Cross Clippy: both Rust targets are installed, but neither cross build can
  run on this host because the C cross-compilers are absent
  (`x86_64-w64-mingw32-gcc` is missing for `x86_64-pc-windows-gnu`;
  `x86_64-pc-windows-msvc` needs `lib.exe`; `aarch64-apple-darwin` needs an
  Apple-targeting `cc`/SDK, and the host `cc` rejects `-arch`). This is an
  environment limitation, not a code failure; the Linux strict Clippy pass is
  clean.

## Risks and open points

- The preflight hashes every file in the share before the first write, so a
  very large share can exceed the 80 s client budget; the run is bounded and a
  re-run resumes, but the operator should expect this on a multi-gigabyte
  share. The preflight also keeps every scanned body and manifest in memory for
  the plan and the bounded commit set, so peak memory scales with the share
  size; a later pass could keep only metadata and re-read the bounded set.
- `complete` in the report means `has_more:false` (no more work in this run),
  matching the plan's example; the batch state is `partial` while any message
  is unresolved. The two are intentionally different.
- A concurrent import for the same channel is refused `service_busy`; two
  channels can import at once because the daemon is single-threaded and each
  chunk commits in its own transaction.
- A missing role directory is refused `legacy_manifest_mismatch` (exit 8)
  rather than imported as an empty role, because the share shape is then
  incomplete; F-053's inventory reports the same condition as a problem. The
  operator can create the empty role directory the assumed layout expects and
  re-run.
- `state_unknown` is an additive content-free problem code (a processed ID that
  matches no share message); the plan named only `state_incomplete`.
- Native macOS and Windows acceptance is deferred to F-065. The Windows and
  macOS cross Clippy targets are installed but cannot build on this host (no
  `x86_64-w64-mingw32-gcc`, no MSVC `lib.exe`, no Apple-targeting `cc`/SDK), so
  only the native Linux strict Clippy pass is recorded here.
- No server migration, no share write, no wake/receipt/claim/notification and
  no hook or clock override.

Verdict: clean
