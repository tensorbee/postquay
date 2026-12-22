# F-022 working review, pass 3 (owner)

Reviewer: DeepSeek (owner). Reviewed: uncommitted working tree on `sprint/s03` over `6e95014`, including the pass-1 registry work and the pass-3 worker, accept-loop and deferred-IPC changes. New files in the diff: `src/workers.rs`, `src/schema_003.sql`, `tests/profiles.rs`, plus the earlier review files.

## Scope

The F-022 acceptance entry in `docs/hld/16-development-backlog.md`, the approved plan `.claude/plans/F-022-design.md`, rulings `.claude/plans/S03-design-rulings.md` (R1, R10), and the full working diff. The pass-2 coordinator finding is the primary retest target.

## Findings

### Resolved High: remote network I/O no longer runs on the service thread

1. One standard-library worker thread per signed-in profile. `src/workers.rs:273` defines `WorkerRegistry`; `ensure` (`src/workers.rs:298`) spawns one named thread per profile and `submit` (`src/workers.rs:332`) hands it a job with a reply `mpsc::Sender`. The worker never opens the journal: `WorkerIdentity` (`src/workers.rs:41`) carries only non-secret metadata and the credential reference, and every journal read/write happens on the service thread. `run_worker` (`src/workers.rs:371`) catches a job panic with `catch_unwind` (`src/workers.rs:384`) and reports `WorkerOutcome::Panicked`; the profile becomes `reauth_required` while other profiles keep working.

2. Deferred remote IPC. `src/service.rs:434` starts an accepting thread that only binds, checks the peer and forwards `Connection` values over `mpsc`; `daemon_loop` (`src/service.rs:349`) drains worker replies, waits at most `WORKER_POLL` (10 ms) for a new connection, and answers local commands synchronously. `dispatch_async` (`src/service.rs:1166`) returns `DispatchResult::Deferred` for remote create, join preview, join, list and logout; `resolve_deferred` (`src/service.rs:2346`) applies the worker report and writes the journal only on the service thread. The pending set is bounded at 64 (`src/service.rs:337`, `src/service.rs:409`) so one local user cannot pin unbounded connections.

3. Reconcile after readiness. `run_daemon` (`src/service.rs:249`) opens the journal, restores profiles, starts workers, binds the endpoint and prints readiness before submitting background reconciliations (`background_reconcile`, `src/service.rs:2159`). A black-holed origin therefore cannot delay the ready line.

4. Transport and authentication isolation. A transport failure on a user-issued create/join/logout returns retryable `service_unavailable` and keeps the provisioning row and operation ID; background/list reconciliation reports `remote_unavailable`. A 401, failed refresh, locked/missing store or panic applies `WorkerStatus` only to the reported profile (`apply_worker_status`, `src/service.rs:2217`) and pauses only its channels. Logout now applies the failed/panic status before returning, so a worker panic during logout also pauses only that profile.

### Fixed during this pass

- `call_with_token` did not clear the cached access token before retrying a 401, so it retried the rejected token instead of refreshing. It now clears the cache and performs exactly one refresh (`src/workers.rs:560`); unit tests `a_401_forces_exactly_one_refresh_and_retry` and `a_second_401_clears_the_token_and_requires_reauthentication` (`src/workers.rs:1058`) cover both outcomes.
- A fatal error in the accepting thread was recorded but never observed by the service loop. `daemon_loop` now checks `AcceptLoop::take_failure` and exits instead of serving forever without new clients.
- A `print_ready` write failure left the accept thread running; the error path now stops it.

## Residual notes

- `login_complete` no longer compensates a failed credential-store write with a server-side logout on the daemon service thread. The CLI performs that revocation when `login_complete` fails (`src/cli.rs`), which is the production caller. A direct IPC caller that bypasses the CLI would leave the exchange grant until logout; this is a deliberate consequence of keeping remote I/O off the service thread.
- Background reconciliation with `full=false` replays provisioning rows and returns before listing; a successful replay followed by a failed list is retried by the next `channel list --all` with the same operation ID. The row is never deleted on a transport failure.
- Windows `Connection` now has `unsafe impl Send` (`src/ipc/windows.rs:33`) because the accepting thread forwards it to the service thread. It is cross-compiled with strict Clippy but not natively exercised here; native Windows/macOS acceptance remains F-065.
- The 2 s IPC client timeout still bounds a client that waits for a slow remote response; the late worker answer is written to a closed socket and ignored, as documented in `docs/system.md` §67.

## Retests and evidence

Commands run on the reviewed tree:

- `cargo fmt --check` — pass.
- `cargo clippy --locked --all-targets -- -D warnings` — pass.
- `cargo test --locked` — 434 passed, 0 failed across 15 test binaries.
- `python3 scripts/verify.py` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — pass.
- `PATH=/tmp/opencode/zig-tools:$PATH CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — pass.

New pass-3 tests:

- `daemon_ready_with_black_hole_origin` (`src/service.rs:4234`): a provisioning row forces a startup replay against a remote whose refresh blocks; `status` is answered within 3 s and again while the replay is in flight.
- `local_status_and_send_responsive_during_remote_create` (`src/service.rs:4266`): while a remote create blocks, local `status` and a local agent `send` complete within 2 s. The send assertion runs on Linux, where sessions are implemented.
- `local_status_and_send_responsive_during_remote_join` (`src/service.rs:4277`): the same responsiveness check while a join preview blocks.
- `transport_failure_keeps_provisioning_row_and_operation_id` (`src/service.rs:4294`): `service_unavailable` is retryable; the row stays `provisioning` and a retry reuses the same channel ID and operation ID.
- `worker_panic_pauses_only_its_profile` (`src/service.rs:4348`): an injected `RemoteApi` panics for one profile; that profile becomes `reauth_required`, the other profile completes a remote create and remains connected.

`tests/profiles.rs` ran natively on Linux against a disposable Secret Service and passed; the Windows/macOS targets are cross-compiled only.

Verdict: clean
