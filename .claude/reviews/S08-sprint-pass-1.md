# S08 sprint review, pass 1 (DeepSeek)

Reviewed: `sprint/s08` at `f402082` (`F-048 Retention controls and automation`), working tree clean. Scope: F-044–F-048. Read `docs/sprints/CURRENT_SPRINT.md`, `docs/sprints/SPRINT_PLAN.md`, the S08 acceptance entries in `docs/hld/16-development-backlog.md`, `docs/retention.md`, `docs/removal.md`, plans F-044–F-048, `.claude/plans/S08-design-rulings.md`, every S08 as-built note, the F-044–F-048 working reviews and the S07 sprint reviews (pass 1–3, fixes 1–2).

## Scope

| Story | Acceptance | Evidence | Status |
| --- | --- | --- | --- |
| F-044 | Preview server retention eligibility without content; stale or changed tickets write nothing. | `tests/server_retention.rs` (6), `tests/retention_eligibility.rs` (3), `tests/cli_retention.rs` (3), unit tests in `src/server/retention.rs`; server schema 013. | done |
| F-045 | Trim one device's local cache offline while another device keeps its history; explicit retrieval rehydrates one thread. | `tests/local_trim.rs` (5), `tests/retention_eligibility.rs` (3), `tests/cli_retention.rs` (3), unit tests in `src/retention.rs`; local schema 13. | done |
| F-046 | Authorised, checkpointed server trim; scoped delete triggers, revision bump, honest residual report, cancel. | `tests/server_trim.rs` (5), `tests/trim_job.rs` (1), `tests/server_messages.rs` (8), unit tests in `src/server/retention.rs` and `src/server/migrate.rs`; server schema 014. | done |
| F-047 | Reconnected devices clear retired copies, hold replies `thread_retired`, converge from a restore, deliver a new message once. | `tests/retirement_convergence.rs` (1), `tests/server_deletions.rs` (2), `tests/restore_regression.rs` (1), `tests/backup.rs` (7), `tests/journal_schema.rs` (2), `tests/sync.rs` (4); local schema 14. | done |
| F-048 | Disabled-by-default local and server policies; fresh-sign-in human grant, grantor recheck, visible pauses, one run per missed slot. | `tests/retention_policy.rs` (3), `tests/tui_retention.rs` (1), `tests/cli_retention.rs` (3), `tests/exit_s08.rs` (1), `tests/service.rs` (30); server schema 015 and local schema 15. | done |

All five stories are `done` in `docs/sprints/CURRENT_SPRINT.md` and the backlog, with as-built notes in `docs/sprints/as-built/S08/`. `scripts/sprint_workflow.py check` reports S08 5 stories, 65 total, 50 done, 15 pending, no ready stories.

## Diff and compatibility

- `git diff --stat s07..HEAD` is 106 files, 32,367 insertions and 2,604 deletions. The name-status inventory shows only additive migrations: `src/server/schema/013_retention.sql`, `014_retention_jobs.sql`, `015_retention_policy.sql`, `src/schema_013.sql`, `schema_014.sql`, `schema_015.sql`. No shipped migration 001–012 was edited or renumbered.
- Server `src/server/migrate.rs:13` has `SCHEMA_VERSION = 15` and `MIGRATIONS` ends at `(13, 013_retention)`, `(14, 014_retention_jobs)`, `(15, 015_retention_policy)`. Local `src/journal.rs:32` has `SCHEMA_VERSION = 15` and `MIGRATIONS` ends at `(13, schema_013)`, `(14, schema_014)`, `(15, schema_015)`. No server 016 and no local 16 exist. Fresh and upgraded paths are exercised by the migration unit tests: 12→13 (`migrates_a_version_twelve_database_and_backfills_retention`), 13→14 (`migrates_a_version_thirteen_database_and_rebuilds_content_free_tables`), 14→15 (`a_failed_version_fifteen_migration_leaves_version_fourteen_intact`), plus the matching local 13/14/15 tests in `tests/journal_schema.rs`.
- Server 013 adds `channel_retention`, `retention_previews`, `retention_audit` and `messages_by_thread` (`messages(channel_id, thread_id)`), so the S07 residual index gap is closed. Server 014 adds `trim_jobs`, `trim_items`, `message_retirements`, rebuilds `message_receipts` and `claim_fencing_counters` without their `messages` foreign key, and recreates the delete triggers scoped to `purging`, a `retiring` job's own `trim_items`, or a `reclaiming` job's unreferenced blob (S8-R7). Server 015 adds `retention_policies`. Local 13 adds `remote_seq`, `evicted_at`, `eviction_reason`, `channels.retention_revision` and `local_trims`; local 14 rebuilds `held_drafts` with `thread_retired` and adds `channels.retirement_applied_revision`; local 15 adds the local policy row and `retention_policy_audit`.
- `PRAGMA foreign_key_list` references to `messages`, `message_attachments` and `blobs` exist only in schemas 006–008 and every one is treated in the retirement path: claims, claim effects, the root `work_assignments` row, attachments and messages are deleted in FK-safe order, and an owning `uploads` row is expired before its `blobs` row. The F-035 override cycle is not involved in the trim path.
- IPC and CLI are additive: `history preview|apply|retrieve|status|cancel|policy|policy status`, `history_trim`, `history_cancel`, `history_policy`, `history_policy_status`; `sync status` adds `retention_revision`, `retirement_applied_revision` and `retired_threads`; `job status` adds `kind:"purge"|"trim"`. Existing envelopes and command names are unchanged. Exit codes match the documented table (`docs/agents.md:74`): `retention_blocked`, `thread_retired`, `job_not_cancellable`, `preview_too_large` → 2; `content_unavailable` → 3; `trim_in_progress`, `stale_preview` → 6; `reauth_required`/`operator_forbidden` → 5. Every history command is refused `operator_forbidden` inside an approved agent session in both `src/cli.rs:459-491` and `src/service.rs:4829-4831`.
- Restore compatibility: `tests/backup.rs::an_older_schema_set_is_migrated_forward_by_serve` rewrites a set to schema 6 with `message_retirements` dropped and `deletions_available:false`, restores it and proves `serve` migrates it to 15. `tests/backup.rs::restore_applies_a_deletion_record_before_serving` proves a tombstone-bearing set with an independent purge log is applied before readiness. `src/backup.rs:1776-1860` reads `channel_tombstones` unconditionally and `message_retirements` only when `table_exists`, so an S07-era (schema 12) set without retirement rows takes the guarded path; `deletions_available` stays tied to `channel_tombstones` and `deletions_count` counts both variants. Both deletion variants validate UUIDs, revision ≥ 1 and non-empty timestamps (`src/backup.rs:178-230`), and the merge identity is kind plus channel (plus message for a retirement) (`src/backup.rs:1725-1737`).
- `Cargo.toml` adds only the `Win32_System_Time` windows-sys feature for `local_cutoff` on Windows; no dependency or feature change alters the protocol.

## Exit demonstration

Command:

```
dbus-run-session -- cargo test --locked --test exit_s08 -- --nocapture
```

Result: exit 0, `test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 5.10s` for the inner run and `5.11s` for the outer run (`/tmp/opencode/s08-exit.log`). There is no `SKIPPED` line; the test ran its body and was not gated off.

The demonstration uses one real `postquay serve`, the synthetic OIDC issuer, a disposable Secret Service and two disposable homes. The laptop trims its own cache with the channel stopped while the server copy stays intact; a queued reply is seeded; the desk signs in freshly and applies a server `TRIM` preview; the published revision is 1; open threads, members and the channel ID survive; the deletion log is content-free; the laptop reconnects, reports `retirement_applied_revision ≥ 1`, clears the retired body and attachments, holds the reply `thread_retired` and never publishes it; a legitimate new message is delivered exactly once; and a pre-trim backup restored with `--deletions` on a replacement host serves no retired content. The test is Linux-only; native macOS and Windows acceptance is deferred to F-065.

## Verify

Command: `python3 scripts/verify.py` → exit 0 (`/tmp/opencode/s08-verify.log`).

- 79 `test result: ok` lines; 1327 passed; 0 failed. `src/main.rs` unit tests are 974.
- Key S08 binaries in the focused run (`/tmp/opencode/s08-focused.log`): `local_trim` 5, `server_trim` 5, `trim_job` 1, `retirement_convergence` 1, `server_deletions` 2, `restore_regression` 1, `retention_policy` 3, `server_retention` 6, `server_messages` 8, `sync` 4, `backup` 7, `journal_schema` 2, `retention_eligibility` 3, `cli_retention` 3, `tui_retention` 1, `cli` 19, `service` 30, `tui` 12, `exit_s07` 1. The full verify run also executes the remaining suites.
- `scripts/sprint_workflow.py check`: S08 5 stories, 65 total, 50 done, 15 pending, no ready stories; `sync_agent_skills` 22 skills in sync; Python unittests 10 OK and 12 OK (skipped=3).
- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo build --locked`, `git diff --check` and `git diff --cached --check` are clean.
- Additional evidence: strict cross Clippy for `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` with the Zig wrappers and `LIBSQLITE3_SYS_USE_PKG_CONFIG=1` → both exit 0. Cross Clippy is not native acceptance; F-065 remains the native gate.

## Missed interactions checked

- F-044: the preview binds actor, channel, generation, revision, cutoff, high-water mark and eligible digest; a trim recomputes the digest and refuses `stale_preview` for `expired`/`consumed`/`generation_changed`/`revision_changed`/`candidate_changed`; an empty set mints no ticket; legal hold, `channel_not_open` and the uniform 404 are checked before content; the local ticket is memory-only, 15 minutes, one per profile and channel, and lost on restart.
- F-045: `insert_message` is `INSERT OR IGNORE`, so a snapshot or events page never overwrites a cleared placeholder and only fills a missing `remote_seq`; `sync::rehydrate_thread` clears `evicted_at`/`eviction_reason` and re-inserts attachments as `remote`; a retired thread answers `content_unavailable` because the server's `thread_id` filter refuses it; the engine excludes spool files, queued/uncertain/held rows and verified handover evidence; F-026 replay never re-downloads evicted content.
- F-046: file deletion always precedes the `blobs` row; an unexpired maintenance lease defers the file to the F-030 sweep, expires the owning upload and keeps the row; a crash between the reclaiming plan and file removal re-selects the same immutable rows; cancel compare-and-sets only non-terminal phases and a late file count cannot rewrite a terminal job; the scoped triggers still refuse a non-item message and a blob outside a `reclaiming` job.
- F-047: the barrier order is tombstone probe, retirement feed, quarantine/regression, then replay, hydration and snapshot; `apply_retirements` applies each page in one transaction, advances `retirement_applied_revision` only on `has_more:false`, is idempotent, holds queued/uncertain/held replies by message, parent or thread, and hands cache files to the file pool only after commit; a page with a higher `retention_revision` is discarded and refetched; the synthetic `source='restore'` job populates `trim_items`, deletes the thread and files, records the proof, bumps the revision with `MAX`, removes the job and verifies zero leftovers; a restored active job is `restore_superseded` or discarded if it is itself a leftover restore job.
- F-048: both scopes are disabled by default; server grant/update/revoke require an active human channel or organisation administrator, a fresh sign-in within 600 s and the exact `POLICY <name> <id8> <days|REVOKE>` phrase; a workload account and a `session_id` body are `operator_forbidden`; a run rechecks the grantor and pauses with `operator_revoked`, `grant_expired`, `legal_hold` or `volume_exceeded`; an archived or purging channel advances the slot without trimming; a missed slot runs once and sets `next_due_at` to now + interval; an update keeps the grantor, grant time, expiry, last run, job, outcome and content-free report.
- S07 fencing: a trim never resets the generation or invalidates assignments; a purge deletes the trim and retirement tables through the extended `DELETE_TABLES` and keeps the tombstone; the local retention revision is fenced against pages, not the generation.
- Authority and content: every retention write route checks `require_active_member`, `require_human_member`, `require_channel_admin` and `require_recent_sign_in`; reads require a human member; another organisation is the uniform 404; the preview, audit, receipt, job report, deletion log, export and TUI screens carry counts, IDs, digests and reason words only, never a body, subject, name, label, path or token; the exported deletion log is 0600.

## Issues

### High 1. A single trim job's retirement revision group can exceed the device's 1 MiB page cap, permanently blocking the retirement barrier

`src/server/retention.rs:2859-2860` sets `MAX_RETIREMENT_RECORDS = 100` and `MAX_RETIREMENT_PAGE_BYTES = 512 * 1024`, but the page loop at `src/server/retention.rs:2915-2934` only stops when the *next* record belongs to a different revision:

```rust
let over = records.len() >= MAX_RETIREMENT_RECORDS || serialized >= MAX_RETIREMENT_PAGE_BYTES;
if over && last_revision != Some(revision) {
    break;
}
```

So one revision group is returned whole with no record or byte ceiling, as the test at `src/server/retention.rs:4651-4680` demonstrates (105 records returned in one page). `trim_request` inserts one `trim_items` row for every eligible thread (`src/server/retention.rs:1327-1370`) and a policy job caps threads at `max_batch_threads` (default 100) but never caps messages per thread, while every `message_retirements` row of a job carries the same published revision (`job.retention_revision + 1`, `src/server/retention.rs:1770-1786`). A manual trim of a large resolved backlog therefore produces one revision group of thousands of records.

The device fetches that page through `src/client/http.rs:1245-1258` with `MAX_PAGE_RESPONSE_BYTES = 1024 * 1024` (`src/client/http.rs:20`); `read_body_with_limit` returns `ClientError::InvalidResponse` when the body is larger (`src/client/http.rs:82-98`). The worker reports `WorkerOutcome::Failed`, and the service retries every 30 s without ever advancing the cursor (`src/service.rs:13196-13212`). Because every events page with `retention_revision > retirement_applied_revision` is discarded (`src/service.rs:14313-14318`) and replay waits for the applied cursor (`src/service.rs:15098`), the channel's ingest and replay stop permanently.

Failure scenario: a channel has 100 resolved threads of roughly 80 replies each (about 8,000 messages), and the operator applies one `TRIM` preview covering all of them. The server returns one revision group of about 1 MiB; the laptop's worker refuses the page as too large; the daemon retries forever; the retired bodies and attachments stay cached on the laptop, contradicting F-047 and S8-R9, the channel never ingests or replays again, and a queued reply is neither held `thread_retired` nor published. No operator command recovers the device; a later trim adds a higher revision group, but the feed still starts at the old oversized group and returns it whole again. The server also builds the whole group in memory, so a very large trim is a memory spike on the server. Fix: use a secondary cursor such as `(retention_revision, message_id)` so a group can be split without skipping records, or bound the projected retirement-record count of a job and split the job; keep the whole-group rule only for groups that fit the client page budget, and add a test that a group larger than `MAX_PAGE_RESPONSE_BYTES` is still deliverable.

### Low 2. A failed policy job exposes the undocumented `policy_revoked` error class

`src/server/retention.rs:808` lists `policy_revoked` among the content-free failure classes, and `src/server/retention.rs:1848-1863` writes it to `trim_jobs.error_class` when a policy job's grantor no longer qualifies. The pause reason is correctly mapped to `operator_revoked` (`src/server/retention.rs:1673-1680`), and `docs/retention.md:47` enumerates the operator-visible pause reasons, but the job's `error_class` word `policy_revoked` appears nowhere in `docs/retention.md`, `docs/agents.md` or `docs/experience.md`; only `operator_revoked` is documented for a revoked actor (`docs/retention.md:47`). Failure scenario: an operator runs `history status JOB_ID` after a policy job fails and sees `error_class:"policy_revoked"`; a runbook or support script keyed to the documented classes treats it as unknown. Fix: document `policy_revoked` as the policy-job failure class (with pause reason `operator_revoked`), or record `operator_revoked` as the class too. This does not affect any write, deletion or convergence path.

## Residual gaps

- F-065 native macOS and Windows acceptance. The S08 exit demonstration, `tests/local_trim.rs`, `tests/retirement_convergence.rs` and the PTY/TUI retention tests are Linux-only; cross Clippy is not native acceptance.
- The S5-O1 live pilot and off-host restore, run by the operator. `backup_expiry` stays `null`/`unknown` until then.
- S09–S11 scope (the remaining backlog) is not part of this sprint.
- The messages `(channel_id, thread_id)` index is no longer a gap: server 013 adds `messages_by_thread`.
- Real `age`, `caddy` and `shellcheck` binaries are not installed in this environment; the encryption, TLS-proxy and shell-lint checks were not exercised here.
- `stale_generation` drafts remain discard-only (S4-R3).

Verdict: changes requested
