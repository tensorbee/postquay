# F-044 working review, pass 3 (DeepSeek fix pass and microscope)

Reviewed: the uncommitted F-044 tree on `sprint/s08` against
`.claude/plans/F-044-design.md`, the binding S08 rulings (S8-R1, S8-R3, S8-R4,
S8-R5, S8-R11 and S8-R12), the S07 rulings it inherits (S7-R3, S7-R11, S7-R12),
`docs/retention.md` § Decide what qualifies, § Preview and commit and
§ Synchronisation and recovery, `docs/removal.md` § Production procedure,
`docs/system.md` § Durable records and § Publish and replay, `docs/agents.md`
§ Operator workflow and § Portable command surface, `docs/experience.md`
§ Day-to-day controls and § Terminal specification, `docs/coordination.md`
§ Handover protocol, and `docs/hld/16-development-backlog.md` § F-044.
This pass fixes every finding in `.claude/reviews/F-044-working-pass-2.md`.

Files changed in this pass (pass-1 work retained):
- `src/retention.rs`: `RetentionMessage.time_confirmed`; local adapter reads
  `message_published` events once and compares the server event time for a
  remote channel; unconfirmed messages are never eligible; new unit tests and a
  `remote_journal` fixture.
- `src/server/retention.rs`: human-only gate on preview and status; phrase
  `TRIM <name> <id8> <count>`; presence-window `unconfirmed`; single-pass
  published-event read and `messages_by_thread` message read.
- `src/server/membership.rs`: `require_human_member` (`kind='human'`).
- `src/cli.rs`: help text `TRIM NAME ID8 COUNT` and the human administrator
  requirement.
- `tests/server_retention.rs`: phrase includes id8; one confirmed and one
  unconfirmed device; workload organisation and channel administrators refused
  on preview and status with no ticket or audit row written.
- `tests/retention_eligibility.rs`: help spelling `TRIM NAME ID8 COUNT`.
- Docs: `README.md`, `docs/agents.md`, `docs/removal.md`, `docs/retention.md`,
  `docs/hld/16-development-backlog.md` § F-044 evidence.
- `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already
  modified by the sprint claim before this story and were not edited here.
  `docs/sprints/as-built/`, `AS_BUILT.md`, `SPRINT_PLAN.md`,
  `SPRINT_TRACKER.md`, `CURRENT_SPRINT.md` and `.claude/plans/` were not edited.

## Findings from pass 2, fixed

1. **High: the server phrase omits the channel ID prefix (S8-R3).** Fixed in
   `src/server/retention.rs::preview`: the phrase is now
   `format!("TRIM {} {} {}", channel.name, &channel.channel_id[..8], count)`,
   the first eight characters of the immutable channel UUID. `tests/
   server_retention.rs::a_resolved_thread_is_eligible_and_the_ticket_binds_it`
   asserts `TRIM pilot <id8> 1` computed from the returned channel ID;
   `tests/retention_eligibility.rs` asserts the help text
   `TRIM NAME ID8 COUNT`. The CLI help and the docs that quoted the phrase
   (`docs/retention.md`, `docs/removal.md`, `docs/agents.md`, `README.md`) now
   carry `<name> <id8> <count>`. The TUI renders the server-supplied phrase
   verbatim, so it needed no text change; a test asserting the wrong text was
   the only other quotation.

2. **High: the human-only check is missing (S8-R4, S8-R12).** Added
   `membership::require_human_member`, which reads
   `org_memberships.kind` for the token's active organisation membership and
   refuses anything other than `human` with `operator_forbidden`. Both
   `retention::preview` and `retention::status` call it immediately after
   `require_active_member` and before `resolve_channel_any`, so a workload
   account is refused before any channel lookup that could reveal content or
   existence. The new test
   `tests/server_retention.rs::a_workload_administrator_is_refused_on_preview_
   and_status` proves a workload organisation administrator and a workload
   channel administrator (which creates its own channel) each get 403
   `operator_forbidden` on `POST .../history/preview` and
   `GET .../retention`, and that no `retention_previews` or `retention_audit`
   row was written. Exit 5 is the existing `operator_forbidden` mapping in
   `src/domain.rs`.

3. **Medium: the local cutoff can use the device clock (S8-R5).** The local
   adapter (`src/retention.rs::local_preview`) now reads the
   `message_published` events once and, for a remote channel, compares the
   event's `created_at`, which the ingest copies from the server page, instead
   of `messages.created_at`, which a locally authored row can set to the device
   clock. A message with no published event, or an empty event time, carries
   `time_confirmed = false` and `evaluate` treats it as `recent_activity`, so it
   is never eligible. A message missing an event no longer disappears from the
   thread model, so a partial thread can never look resolved. New unit tests:
   `the_local_adapter_compares_the_server_event_time_for_a_remote_message`
   (device time 2025, server event time 2030, cutoff 2026: not eligible; cutoff
   2031: eligible) and
   `a_remote_message_without_a_published_event_is_never_eligible`.
   `docs/retention.md` § Decide what qualifies now records the column on each
   side: `messages.created_at` on the server, the ingested
   `message_published.created_at` on the client, with an unconfirmed message
   reported as `recent_activity`.

4. **Medium: the server eligibility read is quadratic.** `load_input` now reads
   the `message_published` events once, in sequence order and bounded by the
   high-water mark, into a `message_id -> (seq, actor)` map, then reads messages
   once through `messages(channel_id, thread_id)` (`messages_by_thread`) and
   sorts each thread by sequence in Rust. The local adapter uses the same
   single-pass shape in its one read transaction. Threads are built in a
   `BTreeMap`, so the input order is deterministic; the engine's result order,
   counts, digest and all existing tests are unchanged.

5. **Low: `devices[].unconfirmed` is always true.** `devices` now takes a
   presence cutoff computed from the injected server clock
   (`now - sessions::STALE_SECONDS`, 300 s) and reports `unconfirmed` only when
   `last_seen_at` is older than that window. The existing ticket test now
   backdates only the member's device and asserts exactly one confirmed and one
   unconfirmed device. `docs/retention.md` states the 300 s presence window.

## Own microscope findings, fixed

6. **Medium, found during this pass: a partial thread could become eligible.**
   The old message/event join silently dropped a message row with no published
   event, which could make the remaining messages of a thread look resolved.
   The single-pass read now keeps such a message with `time_confirmed = false`
   and excludes the thread; a unit test covers it (finding 3's second test).

7. **Low, found during this pass: the CLI help implied any administrator.**
   It now says a human administrator and wraps the phrase correctly; the help
   test asserts the `ID8` spelling.

## Acceptance trace

- Strict UTC boundary: engine unit tests (message at the cutoff excluded) plus
  the server test with a future cutoff; the local adapter test proves the server
  event time, not the device time, is compared.
- New replies keep the parent chain: `a_reply_at_or_after_the_cutoff_keeps_the_
  whole_parent_chain`; high-water bound covered by
  `strict_cutoff_and_high_water_mark_keep_recent_work`.
- Open and pinned work: `resolved_and_standalone_status_are_eligible_but_open_
  work_is_not` and the reserved `pinned`/`disputed` zeros.
- Legal holds: engine unit test and the real-server
  `legal_hold_blocks_the_preview_without_writing`.
- Dedup receipts: `receipts_are_not_part_of_eligibility` and the server audit
  content sweep (no message ID in `counts_json`).
- In-flight transfers and shared files: `every_barrier_has_its_named_reason`
  (`active_transfer`, `effect_in_progress`, `effect_uncertain`) and
  `shared_files_count_once_and_only_when_unreferenced`.
- Human-only operator (S8-R4): workload organisation and channel administrators
  refused on preview and status.
- Server time (S8-R5): server compares `messages.created_at`; client compares
  the ingested event `created_at`; unconfirmed is never eligible.
- Phrase (S8-R3): `TRIM <name> <id8> <count>`, tested from the returned ID.
- Content-free response and audit: existing sweep plus the no-write workload
  refusal; the ticket stores a digest and counts only.
- Agent refusal (S8-R12): existing server and CLI tests; unchanged.
- No clock hook (S8-R11): time is injected; the fixture edits a stopped
  server's SQLite file only.
- Concurrency and stale state: the preview runs in one `BEGIN IMMEDIATE`
  transaction and reads the head, revision, events and messages in it, so a
  concurrent publish cannot commit between the high-water read and the message
  read; the local adapter uses one read transaction on the single-writer
  journal. No new durable state beyond the preview and audit rows, so crash
  recovery is unchanged.
- Redaction: refusals and previews carry IDs, counts, state words and the
  channel name only; no body, subject, path, token or attachment name.
- Unsupported platforms: no new platform-specific code; `local_cutoff` keeps
  its `cfg(unix)`/`cfg(windows)`/fallback split. Native macOS and Windows
  acceptance stays with F-065.

## Retests and evidence

- `cargo test --locked the_local_adapter_compares_the_server_event_time_for_a_
  remote_message` — failed before the fix (`assertion failed: recent.empty`),
  1 passed after.
- `cargo test --locked a_remote_message_without_a_published_event_is_never_
  eligible` — failed before the fix (0 != 1), 1 passed after.
- `cargo test --locked --test retention_eligibility help_documents_the_history_
  preview_surface` — failed before the fix, 3 passed after.
- `cargo test --locked --test server_retention` — 5 passed, 0 failed (phrase,
  devices, workload refusal, empty preview, legal hold, admin/re-auth/404).
- `cargo test --locked retention::` — 14 passed, 0 failed.
- `cargo test --locked --test server_retention --test retention_eligibility
  --test service --test cli --test tui --test server_sync --test
  journal_schema` — 18 + 3 + 29 + 11 + 2 + 5 + 2 passed, 0 failed.
- `cargo test --locked` — 1239 passing test results, 0 failed.
- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo
  clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D
  warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1
  CC_aarch64_apple_darwin=aarch64-apple-darwin-clang
  AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked
  --all-targets --target aarch64-apple-darwin -q -- -D warnings` — exit 0.
  `rustup target list --installed` shows both targets installed.
- `python3 scripts/verify.py` — exit 0, including `git diff --check` and
  `git diff --cached --check`.

## Platform limits

Linux native for every test. Windows x64 (GNU) and macOS ARM64 strict cross
Clippy only; native retention, service and PTY acceptance is deferred to F-065.
Disposable loopback server, synthetic OIDC issuer, `FixedClock` unit tests and
stopped-server SQLite fixtures only; no real keyring, provider, host or agent
message. F-046 owns the trim apply path and the `stale_preview`/`trim_in_progress`
producers; F-045 owns local eviction. The as-built note is integrator-owned.

Verdict: clean
