# F-025 working review, pass 5 (DeepSeek microscope)

## Reviewed revision and diff

Branch `sprint/s04` at `039ff5a` (F-024) plus the uncommitted F-025 working tree. This pass reviews the whole story diff including the untracked files, not only the pass-5 delta.

Pass-5 delta:

- `src/server/stream.rs` — `SocketState`/`Recheck::Expired`, `CLOSE_TOKEN_EXPIRED` = 4001 on the expiry timer, connect recheck, 30 s recheck and per-hint recheck; 1008 kept for revocation, revoked device or grant, disabled membership and caller mismatch; unit test split.
- `src/client/ws.rs` — `CLOSE_TOKEN_EXPIRED` = 4001, `StreamFailure::TokenExpired`, pure `close_failure`, `StreamBackoff::reconnect_now`; unit tests for close mapping and first-rung reset.
- `src/workers.rs` — a 4001 close clears the cached access token, resets the backoff to the first rung and reconnects through `open_stream` (which refreshes); no `StreamAuth`, no pause. A refresh that fails auth pauses; a 1008 close still pauses. Scripted-transport worker tests.
- `tests/server_stream.rs` — the real-binary expiry test now expects 4001; the logout test keeps 1008.
- `src/cli.rs`, `README.md`, `docs/system.md`, `docs/digitalocean.md`, `docs/agents.md` — 4001 expiry wording, 1008 lapse wording, and the channel-joined-after-connect 30 s bound.

Whole-story file list (pass 3 plus this pass): `Cargo.toml`, `Cargo.lock`, `src/server/stream.rs` (new), `src/server/mod.rs`, `src/server/db.rs`, `src/server/http.rs`, `src/server/messages.rs`, `src/client/ws.rs` (new), `src/client/http.rs`, `src/client/mod.rs`, `src/client/oidc.rs`, `src/server/membership.rs`, `src/server/tenancy.rs`, `src/workers.rs`, `src/sync.rs`, `src/service.rs`, `src/tui.rs`, `src/cli.rs`, `tests/server_stream.rs` (new), `tests/support/server.rs`, `tests/credential_store.rs`, `README.md`, `docs/system.md`, `docs/digitalocean.md`, `docs/agents.md`, `docs/experience.md`.

## Scope

Fix pass 5 against `.claude/reviews/F-025-working-pass-4.md`: every finding fixed exactly as specified, with the pass-3 fixes kept. Acceptance traced end to end: "Drop a notification and close the socket. The next poll recovers the missing event while healthy channels keep progressing." I also examined stale state, concurrent writes, failed operations, crash recovery, redaction, organisation isolation and unsupported platforms.

## Pass-4 findings

### High 1: a normal access-token expiry pauses the profile every 15 minutes — fixed

- **Server, separate close code.** `CLOSE_TOKEN_EXPIRED` = 4001 with reason `token_expired` is used by the expiry timer, the connect-time recheck, the 30 s recheck and the per-hint recheck. `socket_state` now returns `SocketState::{Active, TokenExpired, Lapsed}` and `recheck` returns `Recheck::{Allowed, Skipped, Expired, Lapsed}`, so `AuthError::TokenExpired` is split from every other lapse.
- **Server, lapse precedence.** A revoked access token (`lookup_context` → `Ok(None)`), a revoked device, a revoked or missing grant, a disabled membership and an account/device/organisation mismatch all return `Lapsed` and still close with 1008. Revocation is checked before expiry in `lookup_context`, so a revoked-and-expired token is a 1008, not a 4001.
- **Client, quiet reconnect.** A 4001 close maps to `StreamFailure::TokenExpired` through the pure `close_failure` (1008 → `Auth { code: "membership_lapsed" }`, 1013 and every other code → `Transport`).
- **Worker.** On `TokenExpired` the worker clears `cache.access_token`, calls `backoff.reconnect_now(now)` (attempt 0, next attempt now) and reports `Reconnecting` with `backoff_ms: 0`. The next loop iteration reconnects through `open_stream`, so `acquire_token` refreshes the token. No `StreamAuth` is emitted and the profile is not paused. If the refresh returns 401/403 the existing `WorkerFailure::ReauthRequired` path becomes `Auth { code: "invalid_token" }` and pauses; a refresh that fails with `Unavailable`/`InvalidResponse` stays on the ordinary transport retry. After a successful reconnect the exponential step is still 0, so a subsequent transport failure reports the first rung (800–1200 ms), never a grown delay.
- **Tests.** Server unit test `an_expired_token_is_a_quiet_reconnect_and_a_revoked_one_lapses` asserts the 4001/1008 constants, `SocketState::TokenExpired` plus `Recheck::Expired` for an expired token, and `SocketState::Lapsed` plus `Recheck::Lapsed` for a revoked one. The real-binary `an_expired_access_token_closes_the_socket_without_a_hint` now expects 4001, and `a_logout_closes_the_socket_within_the_recheck_window_without_a_hint` still expects 1008. Worker tests: `a_token_expiry_close_refreshes_and_reconnects_without_pausing` (one refresh, one reconnect, no `StreamAuth`, first rung 0 then 800–1200 ms), `a_token_expiry_that_cannot_refresh_pauses_the_profile` (401 refresh → pause, no reconnect), and `a_policy_close_still_pauses_the_profile` (1008 → pause). Client tests cover the close-code split and `reconnect_now`.
- **Docs.** `README.md`, `docs/system.md`, `docs/digitalocean.md`, `docs/agents.md` and `postquay --help` now say expiry closes with 4001 as a quiet reconnect and only a failed refresh pauses; 1008 is reserved for a revoked token, grant or membership.

### Low 2: a channel joined after connect gets no hints for up to 30 s — documented

`visible` is refreshed only by the 30 s recheck, so a newly joined channel's hints are dropped until then. This is acceptable because the polling fallback still delivers its messages. No code change. `docs/system.md` § Remote transport and sign-in and § Publish and replay, `README.md` and `docs/digitalocean.md` now state the bound explicitly as `REAUTH_INTERVAL`.

## Self-review findings and fixes

1. **Overclaiming test message (low).** The server unit-test assertion said the expiry timer closes with 4001, but the timer is covered by the real-binary test; the unit test checks the shared state mapping and constants. The message now says the expired token is a 4001 quiet reconnect. Fixed.
2. **Grammar in the wire-contract table (low).** `docs/digitalocean.md` said "a revoked token, grant or membership lapses closes"; corrected to "closes". Fixed.
3. **Test helper type complexity (style).** Clippy flagged the scripted-transport type; a `ScriptedPoll` alias removes it. Fixed.
4. **Docs consistency sweep.** No remaining sentence claims expiry closes with 1008. `grep` over `README.md`, `docs/*.md` and `src/**/*.rs` found none. Fixed where found.

No other issues: hints stay content-free, the internal `org_id` is never serialized, a foreign-organisation hint is dropped before any database work, one reader connection is reused per socket, the bounded broadcast closes a lagged subscriber with 1013, a revoked channel is skipped, `ready` is chunked at 100 channels, the 256 KiB frame cap and bounded connect/handshake are unchanged, and socket connect/poll/ping stay inside `catch_unwind`. No migration and no schema change (S4-R8); the stream state stays process-local.

## Retests

| Command | Result |
|---|---|
| `cargo fmt --check` | pass |
| `cargo clippy --locked --all-targets -- -D warnings` | pass |
| `cargo test --locked --bin postquay a_token_expiry` | 4 passed (2 client, 2 worker) |
| `cargo test --locked --bin postquay 'server::stream::tests'` | 10 passed |
| `cargo test --locked --bin postquay 'workers::tests::a_policy_close_still_pauses'` | 1 passed |
| `cargo test --locked --test server_stream -- --test-threads=1` | 5 passed in 34.08 s |
| `cargo test --locked` | 480 unit tests plus every integration suite passed; 0 failed |
| `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` | pass |
| `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` | pass |
| `python3 scripts/verify.py` | exit 0 (ledger check, skill drift, workflow and preview tests, fmt, Clippy, build, tests) |

Both cross targets are installed (`rustup target list --installed` lists `x86_64-pc-windows-gnu`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc` and `x86_64-unknown-linux-gnu`).

## Evidence

- Real-binary expiry: `an_expired_access_token_closes_the_socket_without_a_hint` opens a socket with a 3 s access lifetime, reads `ready`, and receives close code 4001 with no hint.
- Real-binary lapse: `ready_then_content_free_hints_then_a_lapsed_grant_closes_with_1008` revokes the observer's device and receives 1008; `a_logout_closes_the_socket_within_the_recheck_window_without_a_hint` receives 1008 after logout.
- Worker: the 4001 test proves exactly one refresh, exactly two connects, no `StreamAuth`, a `Reconnecting` with `backoff_ms: 0`, then a second `Reconnecting` inside 800–1200 ms; the failed-refresh test proves one `StreamAuth` with `invalid_token` and no reconnect; the 1008 test proves one `StreamAuth` with `membership_lapsed` and no reconnect.
- Acceptance: `service::tests::daemon::a_dropped_hint_and_closed_socket_are_recovered_by_the_next_poll` injects a stream that sends `ready`, suppresses the hint and closes; both channels reach `last_seq: 1`, `lag: 0`, with no starvation. `a_lapsed_stream_pauses_only_its_profile_and_does_not_reconnect` keeps the 1008 pause path.

## Platform limits

Linux is exercised natively for the real-binary socket, expiry, logout, revoke and organisation isolation. macOS and Windows are strict-Clippy cross-checked only; native socket acceptance remains deferred to F-065. The Windows and macOS checks used the Zig wrappers in this checkout. No environment-gated test hook exists (R1): timeouts, clock and transport are injected, and the access lifetime is server configuration, not an environment variable.

Verdict: clean
