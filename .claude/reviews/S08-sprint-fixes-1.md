# S08 sprint-review fix pass 1 (DeepSeek)

Owner token: `deepseek`. Branch: `sprint/s08`. Scope: the two confirmed findings in
`.claude/reviews/S08-sprint-pass-1.md` and `.claude/reviews/S08-sprint-pass-2.md`.
No migration was added; server schema stays at 015, local at 15, and every shipped
migration file is byte-identical. No test or clock hook was added (S8-R11). No
git write, sprint-workflow write or as-built edit was made.

## Finding 1 (High). A revision group larger than one page could not be delivered

**Root cause.** `retirements_feed` bounded a page only when the *next* record
belonged to a different revision (`src/server/retention.rs`, old
`MAX_RETIREMENT_RECORDS`/`MAX_RETIREMENT_PAGE_BYTES` loop). One trim job writes
every `message_retirements` row with the same published revision, so a large trim
returned its whole group in one response with no record or byte ceiling. The
client refused a body over its 1 MiB `MAX_PAGE_RESPONSE_BYTES`
(`src/client/http.rs:20`), the worker reported `Failed`, and the retirement
barrier never advanced, permanently blocking ingest and replay. The server also
built the whole group in memory.

**Fix.**

- `src/server/retention.rs:2858-2859` keeps `MAX_RETIREMENT_RECORDS = 100` and
  `MAX_RETIREMENT_PAGE_BYTES = 512 * 1024` as hard per-page bounds.
- `src/server/retention.rs:2868` `retirements_feed` now takes an optional
  `after_message_id` secondary cursor. The query orders by
  `(retention_revision, message_id)` and returns records strictly after
  `(after_revision, after_message_id)`, or only `retention_revision > N` when
  the message cursor is absent (today's request unchanged). It fetches at most
  `MAX_RETIREMENT_RECORDS + 1` rows (one look-ahead), so the server never builds
  an unbounded group.
- The response adds `next_after_message_id` (`null` at a group boundary) and
  `complete_through_revision` (the highest revision every record of which has
  been returned through this page; `R - 1` for a mid-group page, and the
  server's revision on the final page). `next_after_revision`, `has_more` and
  `retention_revision` are kept.
- `src/server/routes/retention.rs:269` parses `after_revision` plus an optional
  UUID `after_message_id`, rejecting any other key.
- `src/sync.rs:118` adds `next_after_message_id` and
  `complete_through_revision` to `RetirementFeed`; `src/sync.rs:820`
  `parse_retirement_feed` validates both. `src/sync.rs:900` `apply_retirements`
  applies each page idempotently and advances
  `channels.retirement_applied_revision` only to `complete_through_revision`.
- `src/sync.rs:514`/`:529` keep the in-run cursor as
  `(next_after_revision, next_after_message_id)`. A restart has no in-run
  cursor and refetches from the persisted applied revision, re-applying the
  group safely.
- `src/service.rs:15069` `background_retirement_checks` submits the secondary
  cursor; `src/service.rs:14164` `apply_retirements_page` applies every page,
  keeps the barrier closed (`retirement_applied` is not marked) until
  `has_more:false` and the applied revision reaches the server revision, and
  continues paging within the same pass. A malformed page that reports more
  without moving either cursor, or a final page short of the server revision,
  is refused instead of looping.
- `src/workers.rs:401`/`:2553` and `src/client/http.rs:516`/`:1247` carry the
  optional cursor through the worker and the HTTP client.

**Tests.**

- `src/server/retention.rs:4739`
  `a_revision_group_larger_than_one_page_is_split_contiguously`: 125 records in
  one revision; proves two pages, at most 100 records and 512 KiB per page,
  contiguous order, no skip or duplicate, `complete_through_revision` 0
  mid-group and 1 on the final page, and a secondary cursor only mid-group.
- `src/server/retention.rs:4809`
  `a_revision_group_larger_than_one_mib_is_delivered_in_bounded_pages`: 10,000
  records (about 1.3 MiB serialised); proves the group exceeds the client's
  1 MiB cap yet every page stays bounded and every record is delivered once, in
  order.
- `src/sync.rs:4256`
  `a_split_group_is_applied_across_pages_and_only_advances_at_a_boundary`:
  applies a mid-group page, asserts the applied revision stays at the previous
  revision and the in-run cursor continues the group, then completes it.
- `src/sync.rs:4302`
  `a_restart_mid_group_reapplies_from_the_applied_revision`: after a mid-group
  page the restarted runtime refetches from the persisted revision, re-applies
  idempotently (0 cleared) and converges on the server revision.
- `tests/retirement_convergence.rs:666`
  `a_large_trim_pages_the_feed_and_clears_every_retired_copy`: real server,
  real daemon and disposable Secret Service. 120 small status threads are
  cached, the server trims them, and the real route splits the one revision
  group into 100 + 20 records. The device clears every retired copy (each row
  empty, `evicted_at` set, `server_retirement`), delivers the new message once
  and resumes ingest (`state=idle`, lag 0, `retired_threads >= 100`). Result:
  passes in about 6 s.

**Docs.** `docs/retention.md` (feed shape, secondary cursor,
`complete_through_revision`, applied-cursor rule), `docs/system.md` (route and
response), `docs/removal.md` (URL), `README.md` and
`docs/hld/16-development-backlog.md` (F-047 evidence) no longer claim a whole
group is returned together.

## Finding 2 (Low). A failed policy job exposed the undocumented `policy_revoked`

**Root cause.** A policy job whose grantor stopped qualifying wrote
`trim_jobs.error_class = 'policy_revoked'` (`src/server/retention.rs`, old lines
1848/1859), and the class list accepted it, while the documented operator word
is `operator_revoked`.

**Fix.** `src/server/retention.rs:803` removes `policy_revoked` from
`TRIM_FAILURE_CLASSES`; `src/server/retention.rs:1847` and `:1858` write
`operator_revoked`; `src/server/retention.rs:1672` maps that class to pause
reason `operator_revoked`. `docs/retention.md` states a running policy job fails
with `error_class:"operator_revoked"` and that there is no separate
`policy_revoked`. The F-046 plan's class list was updated too; historical sprint
reviews were left untouched.

**Tests.** `src/server/retention.rs:5378`
`a_running_policy_job_records_the_documented_operator_revoked_class`: a running
`source='policy'` job whose grantor is disabled fails with phase `failed`,
outcome `failed`, `error_class="operator_revoked"` and policy
`pause_reason="operator_revoked"`.

## Commands and results

- `cargo fmt --check` → clean.
- `cargo clippy --locked --all-targets -- -D warnings` → clean.
- Windows GNU cross Clippy:
  `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings`
  → exit 0.
- macOS ARM64 cross Clippy:
  `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings`
  → exit 0.
- `cargo test --locked --bin postquay` → 977 passed, 0 failed.
- `python3 scripts/verify.py` → exit 0
  (`/tmp/opencode/s08-fixes-verify.log`): 80 `test result: ok` lines, 1332
  passed, 0 failed. Focused binaries: `retirement_convergence` 2,
  `server_retention` 6, `sync` 4, `server_deletions` 2, `retention_policy` 3,
  `journal_schema` 2, `server_trim` 5, `restore_regression` 1, `exit_s08` 1,
  `backup` 7, `local_trim` 5. Python unittests 10 OK and 12 OK (skipped=3).
  `git diff --check` and `git diff --cached --check` are clean.

## Not fixed / residual

- Nothing in either finding remains. Native macOS and Windows acceptance is
  still deferred to F-065; the new large-trim integration test is Linux-only,
  and cross Clippy is not native acceptance.
- Migrations were not touched: server schema 015 and local schema 15, shipped
  files byte-identical.

Verdict: both findings fixed; ready for integrator re-review.
