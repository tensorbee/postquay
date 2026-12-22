# F-025 working review, pass 3 (owner)

Reviewer: deepseek (owner). Reviewed: `sprint/s04` plus the uncommitted F-025 working-tree diff over `039ff5a`, including the pass-2 fixes in `src/server/stream.rs`, `src/client/ws.rs`, `src/workers.rs`, `src/service.rs`, `src/sync.rs` and the tests. No commit, merge, deploy, live-channel contact or real credential was used.

## Scope

F-025 "WebSocket hints and polling fallback". Binding design: `.claude/plans/F-025-design.md`; rulings S4-R1 (no environment-gated test hooks), S4-R7 (no message encryption), S4-R8 (no migration; server stays schema 6 and the local journal stays at its S04 version) and S4-R9 (deferred-command budget unchanged).

This pass resolves every finding in `.claude/reviews/F-025-working-pass-2.md`: High 1 (socket lifetime and re-authorisation), Medium 2 (per-hint database work and cross-organisation routing), Medium 3 (unbounded blocking connect and frames), Medium 4 (`ready` frame size), Low 5 (1008 retries like a network failure) and Low 6 (stream code outside `catch_unwind`).

Files in the reviewed diff:

- New: `src/server/stream.rs`, `src/client/ws.rs`, `tests/server_stream.rs`.
- Modified server: `src/server/db.rs`, `src/server/http.rs`, `src/server/membership.rs`, `src/server/messages.rs`, `src/server/mod.rs`, `src/server/tenancy.rs`.
- Modified client/service: `src/client/http.rs`, `src/client/mod.rs`, `src/client/oidc.rs`, `src/workers.rs`, `src/service.rs`, `src/sync.rs`, `src/tui.rs`, `src/cli.rs`.
- Modified build: `Cargo.toml` (Axum `ws`, `tungstenite` 0.24 with `handshake` and `rustls-tls-webpki-roots`) and `Cargo.lock`.
- Modified tests: `tests/server_stream.rs`, `tests/support/server.rs` (injected access-token lifetime) and `tests/credential_store.rs` (reader lifetime across a daemon restart).
- Modified docs: `README.md`, `docs/system.md`, `docs/digitalocean.md`, `docs/agents.md`, `docs/experience.md` and the `postquay --help` text in `src/cli.rs`.

`docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already modified by the coordinator before this work and are not part of the F-025 diff. The ledger, sprint plan/tracker, as-built records and `.claude/plans/*` were not edited. The integrator owns the as-built record at completion.

## Issues found and fixed during the pass

1. **High 1: an open socket outlived its access token.** `handle_socket` authorised once and rechecked only on a hint. Fixed: the upgrade `Authorization` header is hashed and only the hash is retained; the socket closes with 1008 at `AuthContext.expires_at` through a pinned sleep, and a 30 s `REAUTH_INTERVAL` timer re-runs `socket_state`, which reuses `tokens::lookup_context` (access-token row, device grant, organisation membership) and refreshes the visible-channel set. The token itself is never stored or logged. Real-binary tests prove a short configured TTL closes with 1008 and a logout closes within the recheck window, both with no hint published.
2. **Medium 2: every socket opened a database connection for every hint, including other organisations' hints.** Fixed: the internal `Hint` carries `org_id` and is never serialized; `admits_hint` drops a foreign organisation or a channel outside the socket's visible set before any I/O; one read-only `SocketReader` connection is reused for the socket's lifetime. A unit test proves a foreign-organisation hint does no database work, and the frame test proves no organisation is serialized.
3. **Medium 3: the blocking connect could freeze the worker for minutes.** Fixed: `TcpStream::connect_timeout` at 10 s per resolved address, 10 s handshake read/write, `client_tls_with_config` with rustls webpki roots, 256 KiB `max_message_size`/`max_frame_size`, a 50 ms poll read timeout and a 10 s write timeout. Tests prove a silent listener is bounded and the worker still answers jobs, and a short injected scale keeps the test fast without an environment hook (R1).
4. **Medium 4: a `ready` frame of more than 100 channels caused endless reconnects.** Fixed: the client accepts any channel count bounded by the 256 KiB frame limit and the server sends `ready` in chunks of 100 (and one empty frame for an account with no channels, so the client does not wait for a frame that never comes). Tests cover 150 channels, chunking, the empty frame and a 150-channel client frame.
5. **Low 5: a 1008 close retried like an ordinary network failure.** Fixed: `StreamError` separates `StreamFailure::Auth { code }` from `Transport`; a 1008 close maps to `membership_lapsed`, an upgrade 401/403 maps to `invalid_token`, and only the upgrade path forces one refresh before pausing. The worker pauses, emits `WorkerEvent::StreamAuth`, the service applies `ReauthRequired` through `apply_worker_status`, sets the stream to `polling`, records a process-local pause and stops the worker so no in-flight report can clear it; re-login clears the pause. A late `Connected` report is ignored while paused rather than overwriting the pause reason. A daemon test proves only the affected profile pauses, its stream reads `polling`, and the socket does not reconnect.
6. **Low 6: stream code ran outside `catch_unwind`.** Fixed: connect, poll and ping run inside `guard` (`catch_unwind`); a panic drops the socket, schedules a capped reconnect and leaves the worker serving jobs. `drop_stream` closes under the same guard. Tests prove a panicking transport is contained and the worker still answers.
7. **Test hygiene: a stale WAL mapping hid the logout write.** The Linux credential-store test held a reader connection opened before the daemon restart. On this environment the old connection kept a stale shared-memory mapping, so the test read the pre-logout `connected` row while the daemon had already committed `logged_out` (verified from the daemon's own fresh connection). Fixed by closing the pre-login and pre-restart readers before the daemon restarts; the assertions are unchanged. This is a test-only lifetime fix, not a product change.

## Retests

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 475 unit tests and 137 integration tests (612 unique), all pass. The verify log contains extra result lines because the credential-store and profile harnesses re-exec once.
- `cargo test --locked --test server_stream -- --test-threads=1`: 5 real-binary WebSocket tests pass in 30.2 s (unauthenticated 401, `ready`/hints/replay/lapsed grant, organisation isolation, access-token expiry, logout recheck).
- `cargo test --locked --bin postquay a_lapsed_stream_pauses`: 1 pass.
- `cargo test --locked --test credential_store`: 1 pass after the reader-lifetime fix.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings`: pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings`: pass.
- `python3 scripts/verify.py`: exit 0 (workflow check, generated-skill check, Python tests, fmt, clippy, build, all Rust tests and `git diff --check`).

## Evidence

- **Socket lifetime and authorisation:** `src/server/stream.rs` pins `expires_at`, closes with `CLOSE_POLICY` (1008), runs `REAUTH_INTERVAL` (30 s) rechecks through `SocketReader`/`socket_state` and refreshes `visible`. `tests/server_stream.rs` proves expiry and logout close with no hint; unit tests cover a revoked token, revoked device, disabled membership and unparseable expiry.
- **Routing and cost:** `Hint` carries `org_id` internally; `hint_frame` omits it; `admits_hint` filters foreign organisations and non-visible channels before `spawn_blocking`; one `SocketReader` connection is reused. Unit tests cover the filter and the frame.
- **Bounded transport:** `TungsteniteStreamClient` uses `connect_timeout`, handshake timeouts, 256 KiB frame/message caps, `POLL_TIMEOUT` and `WRITE_TIMEOUT`; `TungsteniteTransport` updates `last_activity` only on real frames. Unit tests cover a silent handshake, a silent connect that still lets the worker answer, and the 150-channel `ready` parse.
- **Chunked `ready`:** `ready_frames` chunks at `READY_CHUNK = 100` and emits one empty frame for an empty account; tests cover 150 channels and the empty frame, and the real-binary test reads `ready` on an empty account.
- **Auth pause:** `StreamFailure::Auth` is separated from `Transport`; `open_stream` forces exactly one refresh only on an upgrade 401/403; `run_worker` pauses and emits `WorkerEvent::StreamAuth`; `drain_worker_events` applies `ReauthRequired`, sets `polling`, records the pause and stops the worker; `apply_worker_status_guarded` ignores a late `Connected` while paused; re-login clears the pause. The daemon test proves one profile pauses, the stream reads `polling`, and `connects == 1`.
- **Panic containment:** `guard` wraps connect, poll and ping; `drop_stream` closes under the guard; tests prove a panicking transport does not kill the worker.
- **No migration:** no schema file, table, column or persisted stream row is added. Server schema stays 6 and the local journal stays at schema 6; stream and pause state are process-local.
- **Docs:** `README.md`, `docs/system.md`, `docs/digitalocean.md`, `docs/agents.md`, `docs/experience.md` and `postquay --help` describe the 30 s recheck and expiry close, org-filtered hints and the reused reader, bounded connect/256 KiB frames, chunked `ready`, the auth pause and panic containment.

## Platform limits

- Linux native: the full unit, integration, real-binary server and real-daemon evidence above was run.
- macOS ARM64 and Windows x64: strict cross-target Clippy passes with the Zig wrappers. No native socket acceptance was run; native macOS and Windows sockets remain F-065.
- The new daemon pause test and the credential-store test are Linux-gated: the daemon test uses the existing Linux-only `seed_remote_channel` helper (the macOS path canonicalisation is covered by other suites), and the credential-store test uses a disposable Secret Service. Both are gated with `cfg`, so macOS and Windows still compile.
- The real-binary stream test uses synthetic accounts, devices, channels and an in-process OIDC issuer only. No real identity provider, keyring, production database, live channel or agent message was contacted.

## Residual gaps

- The 45 s dead-socket timer is implemented and exercised through the injected error path, but no test waits the full 45 s.
- `tests/stream.rs` was not added; an injected `StreamClient` cannot cross the real-binary boundary and S4-R1 forbids environment hooks. The in-process daemon test covers the fallback and pause paths, and `tests/server_stream.rs` covers the server side.
- The server events route is read-only, so it does not itself produce `503 queue_full`; polling treats any 503 as retryable and honours `Retry-After`.
- Archive-driven stream invalidation, attachment streaming and notification/wake behaviour remain future work (F-040, F-029, F-051).
- The integrator owns the as-built evidence and ledger update.

Verdict: clean
