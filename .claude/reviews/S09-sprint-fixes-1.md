# S09 sprint fix pass 1 (DeepSeek, owner `deepseek`)

Fixes `.claude/reviews/S09-sprint-pass-2.md` on `sprint/s09` from HEAD `6650ee4`.
No migration file changed (server 015, local 16), no test or clock hook was
added, and no real credential, keyring, identity provider, coding host or agent
message was used. Every synthetic launcher and service child is stopped by its
test, including on panic.

## Finding 1 (High): a late report overwrote `cancelled`, and cancellation never reached an in-flight launcher

Changes:

- `src/wake.rs:811` — `apply_report` now updates a record only while
  `wake_outcome` is not `cancelled` (`src/wake.rs:826` for `Started`,
  `src/wake.rs:860` for `Finished`). `last_wake_at` advances only when the
  `Started` update actually changed a row (`src/wake.rs:827-839`).
- `src/wake.rs:885` — `WakeSupervisor` gained an unbounded control channel and a
  shared `AtomicU64` sequence. `submit` sends `(sequence, LaunchRequest)` on the
  existing bounded queue (`src/wake.rs:914`); `cancel` sends
  `(sequence, Vec<binding_id>)` (`src/wake.rs:928`).
- `src/wake.rs:971` — the supervisor drains controls and launches, applies each
  cancellation in sequence order, kills matching running children with
  `kill_tree` and waits on them, drops queued launches submitted before the
  cancellation, sends no report for a cancelled child, then spawns and polls.
  `RunningChild` carries its submission sequence (`src/wake.rs:961`).
- Every journal cancellation site in `src/service.rs` now sends the affected
  binding IDs after the journal write: `wake configure --disable`
  (`src/service.rs:5227`), `session_revoke` (`:5475`), `channel stop`
  (`:5639`), `channel detach` (`:5715`), `profile logout` (`:12095`),
  revoked profile grant observed on reconnect (`:14075`) and a tombstone 404
  (`:14969`). `pending_bindings_for_channel` (`src/wake.rs:608`) and
  `pending_bindings_for_profile` (`src/wake.rs:625`) supply the IDs.
- `drain_worker_events`, `apply_worker_status`, `apply_worker_status_guarded`,
  `mark_profile_reauth` and `apply_tombstone` now thread `wake` through
  (`src/service.rs:11502`, `:11538`, `:14041`, `:14917`, `:15289`); the unit
  call site passes `None` (`src/service.rs:17676`).

Tests:

- `tests/wake.rs:615` — `stop_revoke_and_disable_cancel_pending_wakes_and_prevent_a_launch`
  is now deterministic. The old `agent wait` session exited on the first item,
  and `session launch` revokes its session on child exit, which cancelled the
  pending wake before the second message; the test now uses a long-lived
  `PollingSession` (`tests/wake.rs:275`) that loops until a stop file and is
  revoked explicitly. The flake was reproduced at 3/10 failures under parallel
  load before this rewrite.
- `tests/wake.rs:735` — `a_channel_stop_and_a_session_revoke_kill_an_in_flight_launcher`
  writes the launcher's PID and its forked child's PID, then proves a channel
  stop and a session revoke make both processes gone within 5 s (not at
  `max_runtime`), that the record stays `cancelled` with `channel_stopped` or
  `session_revoked`, and that a late supervisor report does not turn it back
  into `launched` (`wait_pids`/`process_running`/`wait_processes_gone` at
  `tests/wake.rs:351`, `:373`, `:386`).
- `src/wake.rs:1879` — `a_report_after_a_cancellation_never_overwrites_it`
  applies a `Started` and a `Finished` report after `cancel_binding` and asserts
  the row remains `cancelled` with `channel_stopped`.

## Finding 2 (Medium): test-spawned daemons and servers had no drop guard

Changes:

- `tests/tui_wake.rs:33` and `tests/tui_retention.rs:37` — a `ServiceGuard`
  wraps `service start`, runs `service stop` on drop, then waits up to 10 s and
  kills/waits if it is still running; `Deref`/`DerefMut` keep the existing
  `Child` calls unchanged.
- `tests/credential_store.rs:91` — `ChildGuard` now wraps the synthetic `serve`
  and both `service start` children (`tests/credential_store.rs:175`, `:194`,
  `:370`); on drop it kills and waits.
- `tests/auth.rs:211` — `ChildGuard` wraps the raw server child in
  `jwks_failure_is_a_retryable_service_unavailable` (`tests/auth.rs:890`), which
  previously killed only on the success path.
- Audit of every other `service start`/`serve` spawn: `attachments`,
  `claims`, `cli_lifecycle`, `coordination`, `detach`, `exit_s07`, `exit_s08`,
  `exit_s09`, `journal_schema`, `leave`, `lifecycle`, `lifecycle_admin`,
  `local_trim`, `profiles`, `purge_job`, `queue`, `retirement_convergence`,
  `server_messages`, `service`, `session`, `sync`, `threads`, `transitions`,
  `trim_job`, `tui`, `tui_coordination`, `tui_lifecycle` all use a
  `ServiceGuard`/`Server`/`DaemonGuard` with `Drop` or a `start` helper that
  owns one. `tests/server.rs` uses its `Server` guard, and `tests/deploy.rs` and
  `tests/cli.rs` only run refused `serve` invocations through `.output()`.
- Stale `serve`/`service start` processes left by earlier runs were killed
  before the final gates; `ps` shows none after the final verify run.

## Finding 3 (Medium): `docs/agents.md:77` overclaimed what `wake status` returns

Changes:

- `docs/agents.md:77` now describes the actual block: binding, channel and agent
  IDs, host label and mode, `enabled`, `configured`, `verified`, `last_wake_at`,
  `awaiting_session`, bounds, the six stage counts and the newest 10 content-free
  failures. It no longer claims the program, arguments, working directory or
  500 records are returned.
- `README.md:29` and `docs/system.md:83`, `:130` were checked and already
  describe retention (newest 500 records for 30 days) separately from the
  status block; `docs/system.md:130` was updated to state that the supervisor
  receives cancelled binding IDs, kills an in-flight process group promptly and
  never lets a late report overwrite `cancelled`.

## Finding 4 (Low): `cancel_profile` and local-trim wake-record coverage

Tests:

- `src/wake.rs:1811` — `cancel_profile_cancels_a_pending_wake_with_its_reason`
  seeds a profile with one pending and one already-started wake record, asserts
  `pending_bindings_for_profile` returns the binding, cancels with
  `CLASS_GRANT_REVOKED`, and proves only the pending row becomes `cancelled`
  with `grant_revoked` while the started row stays `launched`.
- `src/retention.rs:2609` — `a_local_trim_keeps_the_wake_record_as_ids_and_timestamps_only`
  inserts a binding, message, event and a fully populated `wake_records` row,
  applies a local trim, and asserts the message becomes an empty placeholder
  while the wake row survives with its IDs, six timestamps, `launched` outcome
  and no failure class.

## Finding 5 (Low): keep the pre-F-049 inbox bound when `--limit` is omitted

Changes:

- `src/contract.rs:20` — `INBOX_MAX` is the only inbox bound;
  `INBOX_LIMIT_DEFAULT` was removed.
- `src/cli.rs:2493` — `parse_inbox_args` returns `Option<usize>` and only sets
  `Some` for an explicit `--limit` (1..=100). `Route::AgentInbox` carries
  `Option<usize>` (`src/cli.rs:274`, `:400`, dispatch at `:2364`), and
  `agent_inbox` omits `limit` from the IPC request when absent
  (`src/cli.rs:3473`).
- `src/service.rs:6608` — a request with no `limit` uses `INBOX_MAX` (100);
  an explicit limit stays 1..=100. `service::inbox` includes `limit` only when
  present (`src/service.rs:1748`), and `messages::inbox` clamps with
  `INBOX_MAX` (`src/messages.rs:21`).
- Help text now documents the no-limit bound (`src/cli.rs:4649`).
- Docs: `docs/agents.md:5`, `:88`, `README.md:216`, `docs/system.md:24` and
  `docs/hld/16-development-backlog.md:363` now say a request without `--limit`
  returns up to 100 items, the pre-F-049 bound. `skills/postquay/SKILL.md:20`
  already passes `--limit 20` explicitly, so no change was needed.

Tests:

- `tests/agent_contract.rs:39` and `:256` — the fixture runner supports an
  optional `data_at_least` assertion. `tests/fixtures/agent_contract/02_inbox_default.json`
  now asserts the no-limit page carries `messages`, `count`, `next_cursor`,
  `head_seq` and `count >= 1`.
- `tests/agent_contract.rs:458` — `inbox_without_a_limit_returns_up_to_the_pre_f049_bound`
  seeds 25 addressed questions, proves the no-limit page returns more than 20
  and at most 100 with no cursor, then proves an explicit `--limit 20` returns
  20 with a cursor. The assertion fails under the former 20-row default.
- `src/cli.rs:5386` — `inbox_omits_the_limit_when_not_given_and_keeps_the_explicit_bound`
  asserts `None` without `--limit`, `Some(100)` for an explicit 100, and
  `invalid_payload` for 0 and 101.

## Finding 6 (Low): `profile logout` cancels pending wakes

Changes:

- `src/wake.rs:71` adds `CLASS_PROFILE_LOGGED_OUT = "profile_logged_out"`.
- `src/service.rs:12088-12095` — `profile logout` collects the profile's pending
  bindings, cancels with `profile_logged_out`, and sends them to the supervisor
  after pausing the profile's channels.
- `src/cli.rs:4079` and `src/service.rs:16074` and the documented error lists
  include `profile_logged_out`; `docs/agents.md:83`, `:193` and
  `docs/system.md:130` name it. The logout test in `tests/wake.rs` covers the cancellation path
  through the supervisor.
- `mark_profile_reauth` also cancels a revoked device or grant with
  `grant_revoked` (`src/service.rs:14061`), and that path is covered by the
  profile-revocation unit test.

## Finding 7 (Low): wait across an archive or purge

Tests:

- `tests/agent_wait.rs:284` — `wait_reports_a_channel_archive_instead_of_a_timeout`
  marks the local channel archived while a wait is pending and asserts exit 2,
  `channel_not_open`, `retryable:false`, and no data, never a timeout.
- `tests/agent_wait.rs:315` — `wait_reports_a_local_purge_instead_of_a_timeout`
  deletes the bindings and marks the channel purged, then asserts exit 5,
  `session_invalid`, `retryable:false`, and no data.

## Gates and results

- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- Windows cross Clippy:
  `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings`
  — exit 0.
- macOS ARM64 cross Clippy:
  `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=/tmp/opencode/zig-tools/aarch64-apple-darwin-clang AR_aarch64_apple_darwin=/tmp/opencode/zig-tools/aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings`
  — exit 0.
- `python3 scripts/verify.py` — exit 0 twice; each run reports 88 test binaries,
  1421 passed, 0 failed.
- `cargo test --locked --test wake` five consecutive runs — 7 passed, 0 failed
  each (about 11.6 s per run).
- Focused evidence: `cargo test --locked --bin postquay wake::` — 15 passed;
  `cargo test --locked --bin postquay retention::tests::a_local_trim` — 1 passed;
  `cargo test --locked --bin postquay cli::tests::inbox_omits` — 1 passed;
  `cargo test --locked --test agent_wait` — 9 passed;
  `cargo test --locked --test agent_contract` — 5 passed;
  `cargo test --locked --test tui_wake --test tui_retention` — 1 + 1 passed;
  `cargo test --locked --test credential_store` — 1 passed.
- `git diff --check` and `git diff --cached --check` — clean. No migration file
  changed: server schema 015 and local schema 16 are untouched, and no 016
  server migration was added.

## Notes and limits

- Native macOS and Windows launcher, process-group and PTY behaviour remains
  statically cross-checked only; native acceptance stays deferred to F-065.
- OS desktop notifications remain deferred (S9-R2 external gap).
- No live channel, server, keyring, identity provider or coding host was used;
  all fixtures, messages, launchers and sessions are synthetic and disposable.

Verdict: clean
