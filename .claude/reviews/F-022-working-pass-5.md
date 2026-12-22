# F-022 working review, pass 5 (implementer)

Reviewer: DeepSeek (owner token `deepseek`). Reviewed: the uncommitted working tree on `sprint/s03` over `6e95014` — the full F-022 tree after pass 3 plus this pass's fix. The pass-5 change is confined to `src/ipc/mod.rs`, `src/ipc/unix.rs`, `src/ipc/windows.rs`, `src/service.rs`, `src/domain.rs`, `src/cli.rs`, `README.md`, `docs/system.md`, `docs/agents.md` and `docs/experience.md`. The rest of the story tree (`src/journal.rs`, `src/schema_003.sql`, `src/profiles.rs`, `src/bindings.rs`, `src/workers.rs`, `src/client/`, `src/snapshot.rs`, `src/tui.rs`, `src/ui.rs`, `src/main.rs`, `src/messages.rs`, `src/session.rs`, `tests/journal_schema.rs`, `tests/service.rs`, `tests/profiles.rs`, `docs/digitalocean.md`) is unchanged by this pass.

## Scope

The pass-4 Medium finding: the CLI gave up on deferred remote commands after the 2 s IPC budget while the daemon kept working for up to 75 s, so a slow create or join looked failed but succeeded. No ledger, plan or as-built file was edited.

## Changes

1. **Portable per-connection read budget.** `ipc::Connection::set_read_timeout` is implemented on Unix (`UnixStream::set_read_timeout`), on Windows (a `read_timeout` field that `overlapped_read` uses instead of the constant, with a `millis()` conversion that clamps zero to 1 ms) and as a no-op on unsupported platforms. `ipc::DEFERRED_READ_TIMEOUT` is 80 s, above `workers::WORKER_RESULT_TIMEOUT` (75 s), which itself covers one 30 s HTTP call (`client::http::HTTP_TIMEOUT`) plus one refresh round trip.
2. **Budget selection.** `service::client_read_timeout` gives 80 s only to the five commands a worker answers (`channel_create_remote`, `channel_join_preview`, `channel_join`, `channel_list`, `profile_logout`) and keeps `ipc::IO_TIMEOUT` (2 s) for everything else. `request_with` now resolves the state path and delegates to `request_at`/`request_at_with`; this is a plain function parameter, not an environment-gated hook (R1 holds).
3. **Actionable timeout.** `ipc::is_timeout` treats both `TimedOut` (Windows) and `WouldBlock` (Unix socket timeout). A client timeout on a deferred command becomes `ServiceError::ClientTimeout(command)`, which `cli::service_error_body` maps to `ErrorBody::remote_pending`: code `remote_unavailable`, retryable, exit 4. For a write it says the operation may complete in the background and names the check command (`channel list --all`, or `profile list --all` after logout); a remote read is retried. The daemon's own 75 s answer (`remote_timeout`) now carries the same guidance, selected by deferred kind.
4. **Tests.** `ipc::unix::applies_a_per_connection_read_timeout`; `ipc::recognises_both_socket_and_pipe_timeout_kinds`; `ipc::windows::converts_read_budgets_to_milliseconds` (cfg(windows)); `service::tests::daemon::remote_create_answered_after_three_seconds_succeeds_at_the_client`; `local_status_keeps_the_two_second_budget_while_a_remote_create_waits`; `only_worker_answered_commands_use_the_longer_client_budget`; `a_client_timeout_is_reported_as_a_deferred_remote_outcome`; `cli::tests::a_client_timeout_explains_background_completion_and_how_to_check`.
5. **Docs.** README, `docs/system.md` (§ Durable records), `docs/agents.md` (operator commands and exit codes) and `docs/experience.md` (first launch) describe the 2 s local budget, the 80 s deferred budget, the actionable timeout and the read/write distinction.

## Issues found during this review and fixed

- **Unix timeout kind.** The first implementation mapped only `io::ErrorKind::TimedOut`. A real Unix socket read timeout reports `WouldBlock`, so a Unix client timeout would have surfaced as `io_error` with no guidance. Added `ipc::is_timeout` and a unit test covering both kinds.
- **Daemon-side message.** The daemon's 75 s answer still said only "retry when the service is reachable"; it now names the background completion and the check command, with a retry-only message for reads.
- **Test state directory.** The new daemon tests first used `tempfile::tempdir()` directly; `request_at` verifies the owner-only state directory, so they failed with `state directory must be owner-only`. Added a `private_state()` helper that sets 0700 (the daemon module is `cfg(unix)`).
- **Stale documentation.** `docs/system.md` still claimed a client that hits the 2 s timeout gives up; rewritten.

## Acceptance trace

- **"Join a remote project while a local project runs."** Unchanged and still exercised by `tests/profiles.rs::profiles_and_channels_end_to_end`; the preview and redeem now wait up to 80 s at the CLI, so a slow droplet reports its real result instead of a false failure.
- **"A failed login pauses only its own profile."** Unchanged; the isolation, re-login and secret-sweep tests still pass.
- **Pass-4 requirement 1 (wait longer than 75 s).** `only_worker_answered_commands_use_the_longer_client_budget` asserts 80 s for the five worker-answered commands and 2 s for `status`, `channel_create` and `profile_list`; `remote_create_answered_after_three_seconds_succeeds_at_the_client` proves a 3 s remote create reaches the production client path as success with the remote ID and `observed='stopped'`.
- **Pass-4 requirement 2 (actionable message).** `a_client_timeout_is_reported_as_a_deferred_remote_outcome` forces the short budget and asserts `ServiceError::ClientTimeout`, code `remote_unavailable`, exit 4, retryable, and the background/check text; the CLI test covers create, logout and the read variant.
- **Pass-4 requirement 3 (local status keeps 2 s).** `local_status_keeps_the_two_second_budget_while_a_remote_create_waits` gets `status` in under 2 s while a create is blocked; the older `local_responsiveness` tests still pass.

## Risks examined

- **Stale state.** A client that still times out leaves the daemon's pending entry, bounded by `MAX_PENDING_REMOTE` (64) and removed at 75 s. A late worker answer is written to a closed connection and discarded. Create and join recover from the persisted operation ID and the `channel list --all` replay/adoption; logout is retried, and the secret is deleted only when the service resolves the report. Calls slower than 75 s were already dropped before this pass; the message now tells the user to check before retrying.
- **Concurrent writes.** Unchanged: only the service thread writes the journal; workers publish reports over `mpsc`.
- **Failed operations.** A `set_read_timeout` failure or a send failure stays `io_error`; only a deferred-command read timeout becomes `ClientTimeout`.
- **Crash recovery.** Unchanged; provisioning rows replay with the same operation ID.
- **Redaction.** The new messages contain command names only; no token, secret, invitation or response body.
- **Unsupported platforms.** The stub implements the setter and the code compiles for all three targets. Windows runtime timeout behaviour is compile-checked only; its millisecond conversion has a `cfg(windows)` unit test.

## Evidence

- `cargo fmt --check` — pass.
- `cargo clippy --locked --all-targets -- -D warnings` — pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — pass.
- `cargo test --locked` — 441 `test result: ok` passed lines, 0 failed, 15 result lines: 13 test binaries plus two re-exec children (`tests/credential_store.rs` and `tests/profiles.rs` print a second `1 passed` under their disposable Secret Service). Distinct tests: 439 — unit 326, auth 14, cli 10, credential_store 1, journal_schema 2, lifecycle 10, profiles 1, server 12, server_membership 8, server_tenancy 8, service 27, session 13, tui 7.
- Focused runs: `cargo test --locked applies_a_per_connection_read_timeout` 1 passed; `recognises_both_socket_and_pipe_timeout_kinds` 1 passed; `remote_create_answered_after_three_seconds_succeeds_at_the_client` 1 passed (3.11 s); `local_status_keeps_the_two_second_budget_while_a_remote_create_waits` 1 passed; `only_worker_answered_commands_use_the_longer_client_budget` 1 passed; `a_client_timeout_is_reported_as_a_deferred_remote_outcome` 1 passed; `a_client_timeout_explains_background_completion_and_how_to_check` 1 passed.
- `python3 scripts/verify.py` — exit 0.

## Platform limits

Native evidence is Linux only. macOS ARM64 and Windows x64 are statically cross-checked with strict Clippy; the Windows named-pipe timeout path is not natively exercised here, and native macOS/Windows runtime acceptance remains F-065. No real credential store, identity provider, host or agent message was used; tests use synthetic data and disposable state.

Verdict: clean
