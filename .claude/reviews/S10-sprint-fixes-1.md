# S10 sprint review fix pass 1

Owner: `deepseek` (implementer). Branch `sprint/s10`, base commit `4079c50`.
Scope: the six binding findings in `.claude/reviews/S10-sprint-pass-2.md`.
S10-R7a, S10-R8, S10-R9 and S10-R10 override the earlier plans. No migration was
added: local stays 19 and server stays 015. Every test uses synthetic disposable
data in `/tmp`; no real share, coding host or model credit was touched.

## Finding 1 (S10-R8): parity ignores adapter traffic

Fix:
- `src/legacy/cutover.rs:1074` `evidence_rows` builds one per-message evidence map
  from `legacy_import_messages` (manifest digest + `legacy_created_at`),
  `legacy_ingest` (same verified share digest + journal `created_at`) and
  `legacy_publish` state `published` (writer digest recomputed from the journal).
- `src/legacy/adapter.rs:1588` `published_manifest_digest` reconstructs the exact
  `message.json`/`body.txt`/attachment list the writer built, with the same
  `json!` key order and F-028 digest.
- `src/legacy/cutover.rs:1189` `compare` now matches a share message only when
  evidence digest and timestamp agree; a mismatch is `share_unmatched` with IDs,
  evidence IDs absent from the share are `missing_from_share` with IDs, and
  `counts_equal` requires `matched == evidence`, zero unmatched and zero invalid
  names. ID arrays are bounded at 64 (`src/legacy/cutover.rs:1408`) so the stored
  report stays under `MAX_REPORT_JSON` 8192.
- `src/legacy/adapter.rs:1720` `existing_matches` and `src/legacy/import.rs:990`
  `existing_messages`, plus `src/legacy/import.rs:332` `known_legacy_digests`,
  treat an existing message as present when import, ingest or published evidence
  matches; a bare ID collision stays `id_collision`/`content_changed`.
- `src/service.rs:8194` passes the attachment role map into `preflight_ingest`.

Test: `tests/legacy_cutover.rs:1265`
`the_documented_runbook_order_with_live_traffic_reaches_parity` runs the
documented order (import, attach and start, live ingest both directions, plan,
freeze, import-delta, parity, activate) and asserts `equal:true`,
`share.matched:5`, `share.unmatched:0`, `import.messages:5`, no body marker, and
activation. Existing `parity_mismatch_crash_resume_detach_and_export_refusals`
and `activate_rechecks_the_share_and_the_peer_lock` still pass.

## Finding 2 (S10-R9): an unresolved reply passes parity

Fix:
- `src/legacy/cutover.rs:1172` `unresolved_share_ids` returns every share reply
  whose parent or thread root is absent.
- `src/legacy/cutover.rs:702` `activation_unresolved` refuses
  `legacy_conflict {reason:"unresolved_replies", count}` unless the operator
  accepts exactly the recorded/fresh count.
- `src/legacy/cutover.rs:453` `activate` records each accepted reply as
  `legacy_quarantine` `item_kind='message'`, `reason='missing_parent'` (ID only)
  in the activation transaction.
- `src/legacy/cutover.rs:1763` `build_export` merges stored `legacy_quarantine`
  rows into `quarantine.json`, mapping the six fixed reason words and
  deduplicating.
- `src/cli.rs:217`/`:2369` parse `--accept-unresolved COUNT`; `src/service.rs:1950`
  and `:9293` carry it through `PendingCutover.accept_unresolved` and the
  activation flow.

Test: `tests/legacy_cutover.rs:1404`
`an_unresolved_reply_needs_explicit_acceptance_and_is_quarantined` proves parity
is equal with `unresolved_replies:1`, refusal without the flag and with the wrong
count (state stays `parity_ok`), acceptance with the exact count, the quarantine
row, and the later rollback bundle carrying the orphan with no content.
`src/cli.rs:6109` covers valid/duplicate/non-numeric/negative and non-activate
spellings; `tests/cli.rs` checks the help text.

## Finding 3 (S10-R10): attach wrote to the source share

Fix: `src/legacy/adapter.rs:650` `attach_share` now only canonicalises the root,
reads `channel.json` and validates the role directory. It no longer takes
`writer::lock_role` or calls `writer::remove_stale_temps`; `start_adapter` still
takes the lock and removes only its own stale temporaries.

Tests:
- `tests/legacy_adapter.rs:391` `attach_is_read_only_and_never_creates_a_lock`
  compares the full entry set before/after attach and asserts no `.lock`.
- `tests/legacy_adapter.rs:493` now proves a second home can attach but
  `channel start` refuses `legacy_writer_conflict` (exit 6) while the first
  adapter holds the lock, then starts after the first stop.
- `tests/service.rs:2307` `a_legacy_role_lock_is_held_while_running_and_released_on_stop`
  follows the same corrected contract.
- `tests/exit_s10.rs:375` snapshots the untouched share before the first
  inventory, attaches without starting the adapter on the source share, and
  compares entry set, bytes, modes and mtimes after the rollback export.

## Finding 4: two safety refusals untested

Tests: `tests/legacy_cutover.rs:1552`
`a_pending_publication_refuses_a_local_trim_and_a_frozen_cutover_refuses_start`
seeds a pending publication and a resolved local thread, previews with
`--before 2030-01-01T00:00:00Z`, and proves `history apply` refuses
`legacy_conflict {reason:"pending_publication"}` while pending and after freeze
(held), leaving the body in place; it then proves `channel start` refuses
`legacy_conflict {reason:"cutover_frozen"}` on the frozen attachment and the
channel stays stopped. Guards are `src/service.rs:10697` and `:6618`.

Supporting fix: `src/retention.rs:652` exempts an attached legacy channel from
the `local_only_history` barrier. A purely local channel keeps that barrier (its
only copy must not be trimmed), while an attached legacy channel's local preview
is real because the source share keeps the bytes; this matches the documented
F-054 behaviour and makes the pending-publication guard reachable. Covered by the
same test and the existing `tests/local_trim.rs` suite.

## Finding 5 (S10-R7a): absolute paths in status

No code change, as ruled. Documented the exception in
`docs/legacy-protocol.md:213` and `:279`: `legacy status` and
`legacy cutover status` may show the operator's own `share_root` and export
directory; inventory, parity reports, `quarantine.json`, logs and wake records
stay share-relative or ID-only. `README.md:150` records the same exception.

## Finding 6: non-UTF-8 share entries were silently dropped

Fix:
- `src/legacy/share.rs:87` `DirListing { names, invalid }`; `list_dir` counts
  non-UTF-8 names without carrying them.
- `src/legacy/inventory.rs:398`/`:624` report `invalid_name` with role and count
  only; the role-level problem has `relative_path:null`.
- `src/legacy/import.rs:89`/`:655`/`:908` carry `invalid_names` in `ShareScan` and
  report `invalid_name` problems; `src/legacy/import.rs:1302` refuses a message
  directory with an unrepresentable entry.
- `src/legacy/adapter.rs:785` reports `Event::Problem {code:"invalid_name"}`
  once per changed count with the peer role only.
- `src/legacy/cutover.rs:1189` adds `share.invalid_names` to parity and requires
  zero for `counts_equal`.

Tests:
- `src/legacy/inventory.rs:880` (Linux) role-level inventory problem.
- `src/legacy/import.rs:1668` (Linux) preflight problem.
- `tests/legacy_cutover.rs:1658` (Linux) inventory + import problem and parity
  exit 8 with a `counts` mismatch, `invalid_names:1` in status.
- `tests/legacy_cutover.rs:1750` (Linux) running adapter reports `invalid_name`
  without name bytes.

## Docs

`docs/legacy-protocol.md` (attach read-only, S10-R7a, evidence parity,
`--accept-unresolved`, invalid names), `docs/delivery.md`, `docs/retention.md`,
`README.md`, the CLI help, and the one allowed sentence in
`docs/sprints/as-built/S10/F-056.md:16`. No other as-built file, ledger or plan
was touched.

## Checks

All commands run from `/data/projects/postquay` on Linux:

- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — exit 0.
- `cargo test --locked --test exit_s10 -- --nocapture` — 1 passed, `exit_s10 completed in 595 ms (never skipped)`; Linux-only.
- Focused suites: `legacy_cutover` 10 passed, `legacy_adapter` 13 passed,
  `local_trim` 6 passed, `service` 33 passed, `cli` 30 passed, `--bin postquay`
  1082 passed.
- `python3 scripts/verify.py` — exit 0; 93 cargo test runs, 1547 tests passed,
  0 failed, plus the Python unittest and sprint/skill checks, `cargo fmt`,
  strict Clippy, `cargo build` and `git diff --check`.

Platform limits: `exit_s10` and the non-UTF-8 filesystem tests are Linux-only by
design; Windows and macOS were checked with strict cross Clippy only, and native
acceptance on both remains deferred to F-065. No live channel, server, host
launch or real legacy share was used (S9-O1, S10-O1).

## Self-review of the full diff

- Stale state: parity reads a fresh scan after the worker returns; activation
  re-scans and still uses the durable CAS. Evidence is rebuilt from the journal
  at each call, never cached.
- Concurrent writes: only `channel start` takes the role lock; activation and
  rollback stay in `BEGIN IMMEDIATE`; accepted quarantine rows commit with the
  activation.
- Failed operations: a refused activation writes no state and no quarantine; a
  failed rollback export still leaves the stored quarantine intact; an
  unrepresentable entry is refused rather than dropped.
- Crash recovery: the S10 state machine and CAS transitions are unchanged; the
  accepted rows are durable before `active`.
- Redaction: new reports carry IDs, counts and role/state words only; invalid
  names are never carried; `quarantine.json` carries IDs, kinds and reasons only.
- Portability: the writer digest uses serde_json's deterministic key order and
  the same F-028 helper; non-UTF-8 tests are `cfg(unix)`; Windows/macOS cross
  Clippy is clean.

Verdict: clean
