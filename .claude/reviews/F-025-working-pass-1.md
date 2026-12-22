# F-025 working review, pass 1 (owner)

Reviewer: deepseek (owner). Reviewed: `sprint/s04` plus the uncommitted F-025 working-tree diff. No commit, merge, deploy or live-channel contact was performed.

## Scope

F-025 "WebSocket hints and polling fallback" on branch `sprint/s04`. Binding design: `.claude/plans/F-025-design.md`; rulings S4-R1 (no environment-gated test hooks), S4-R7 (no message encryption), S4-R8 (no migration; server stays 6 and the local journal stays at its S04 version) and S4-R9 (deferred-command budget unchanged). The diff adds a Tenant `GET /v1/events` WebSocket that emits a `ready` frame and content-free `{channel_id, head_seq, generation}` hints, a bounded 64-hint broadcast with lag closure, a per-hint membership recheck on read-only WAL connections, a blocking `tungstenite`/rustls profile client with ping/backoff/`Retry-After`, a hint-driven polling scheduler with 30 s/120 s jittered intervals, eight fetches per tick, single-flight and round-robin, process-local `stream`/`backoff_ms`/`next_poll`/`last_hint_at` fields in `sync status`, a distinct TUI stream label, and documentation. No schema object, migration, exit code or persisted stream row is added.

Files in the reviewed diff:

- New: `src/server/stream.rs`, `src/client/ws.rs`, `tests/server_stream.rs`.
- Modified server: `src/server/db.rs`, `src/server/http.rs`, `src/server/membership.rs`, `src/server/messages.rs`, `src/server/mod.rs`, `src/server/tenancy.rs`.
- Modified client/service: `src/client/http.rs`, `src/client/mod.rs`, `src/client/oidc.rs`, `src/workers.rs`, `src/service.rs`, `src/sync.rs`, `src/tui.rs`, `src/cli.rs`.
- Modified build: `Cargo.toml` (Axum `ws`, `tungstenite` 0.24 with `handshake` and `rustls-tls-webpki-roots`) and `Cargo.lock`.
- Modified docs: `README.md`, `docs/system.md`, `docs/digitalocean.md`, `docs/agents.md`, `docs/experience.md`, and the `postquay --help` text in `src/cli.rs`.

`docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already modified before this work and are not part of the F-025 diff. The ledger, sprint plan/tracker, as-built records and `.claude/plans/*` were not edited. The plan asks for evidence in `docs/sprints/as-built/S04/F-025.md`, but the binding instruction for this task forbids editing `docs/sprints/as-built/`; the evidence is recorded here and in `.claude/scratch/F-025-progress.md` instead, and the integrator owns the as-built record at completion.

## Issues found and fixed during the pass

1. **The reconnect backoff reset on connect instead of after 60 s up.** `StreamBackoff::connected` cleared the attempt count immediately, so a flapping socket always retried at 1 s. Fixed: `connected` records the connection time only; `note_healthy` clears the attempt after `BACKOFF_RESET_AFTER` (60 s). The unit test now proves a quick reconnect doubles to 2 s and only a 60 s connection resets.
2. **The 45 s dead-socket deadline could never fire.** `TungsteniteTransport::poll` refreshed `last_activity` on every `Ok(None)`, including a read timeout, so an idle socket looked alive forever. Fixed: activity updates only on a text, ping, pong or control frame; a timeout leaves the timestamp alone.
3. **A baseline poll could duplicate a page just continued by `follow_up_sync`.** When the startup/`ready` fetch was in flight, `poll_sync` skipped the channel without recording `poll_due`; after the follow-up pages finished, the next loop saw an empty `poll_due` and submitted the same page again. The strict F-024 daemon test exposed this. Fixed by scheduling the next baseline interval whenever a channel is due, before the in-flight check, so a continued page does not trigger an immediate second baseline fetch.
4. **Polling ran while the hint socket was connected.** The fallback schedule was unconditional, so a healthy socket still polled every 30 s. Fixed with `stream_connected` plus a `ready_due` set: a connected profile polls only when a hint or `ready` frame owes a fetch. `ready_due` is consumed only after a job is submitted, so a failed reconnect fetch is retried.
5. **The active-channel definition ignored recent activity.** Only an enabled binding made a channel active. Added a ten-minute activity window fed by hints and `ready` frames, so a channel without a binding still polls at 30 s while it is changing.
6. **`note_polling` erased the reconnect backoff.** A successful poll replaced the `reconnecting` state with `polling` and `backoff_ms: 0`, hiding how long until the next socket attempt. Fixed: the state becomes `polling` while the existing `backoff_ms` and `last_hint_at` are preserved.
7. **The F-024 daemon test broke under the short test poll scale.** The new scheduler ran every 0.3 s in the shared test helper and fetched the duplicate page twice. Fixed by separating `DaemonTuning::default()` (production intervals) for the shared helper from a `start_daemon_fast` helper used only by the F-025 recovery test. The F-024 test now runs with the documented 30 s/120 s schedule.
8. **The TUI bar test was too narrow for the added label.** The existing 80-column assertion truncated `stream: reconnecting`; the new test uses 100 columns and keeps the exact `profile: eng · online · stream: polling` assertion in the existing test.

## Retests

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 464 unit tests and 135 integration tests (599 unique tests), all pass. The verify log contains 604 passing result lines because the credential-store, profile and server-message proxy harnesses re-exec once each.
- `cargo test --locked --test server_stream -- --test-threads=1`: 3 real-binary WebSocket tests pass.
- `cargo test --locked --bin postquay sync_catch_up` and `a_dropped_hint_and_closed_socket`: pass after the scheduler fix.
- `python3 scripts/verify.py`: exit 0 (workflow check, generated-skill check, Python tests, all Rust tests, fmt, clippy, build and `git diff --check`).
- Cross-target strict Clippy: not run. The Windows GNU and macOS ARM64 Rust targets are installed, but no Zig wrapper or MinGW toolchain is present in this environment; `cargo clippy --target x86_64-pc-windows-gnu` stops in `cc-rs` with `failed to find tool "x86_64-w64-mingw32-gcc"`. This is a missing toolchain, not a code failure.

## Evidence

- **Route and auth:** `src/server/http.rs` adds `GET /v1/events` as `Tenant` and the route table now has 33 entries. The existing extractor reads only `Authorization: Bearer` from the upgrade headers (`src/server/auth/extractor.rs`), never a query string. The real-binary test proves an unauthenticated upgrade is 401; the axum unit test proves an authenticated non-upgrade request is 400 `invalid_request`.
- **Content-free hints:** `src/server/stream.rs` defines `Hint {channel_id, head_seq, generation}` and `hint_frame`/`ready_frame`; the unit test asserts the frame contains no body or subject. `src/client/ws.rs` rejects a hint with any key beyond `type`, `channel_id`, `head_seq`, `generation`. `src/server/messages.rs` publishes a hint only after `transaction.commit()`; the unit test proves one hint after a commit, none for a byte-identical replay and none for a rolled-back append.
- **Membership recheck:** `src/server/stream.rs` re-reads the active organisation membership, device grant and channel membership on a read-only WAL connection for every hint. Unit tests prove a revoked channel is skipped, another organisation is skipped, and a lapsed grant closes with 1008. The real-binary test revokes the observer's device and observes close code 1008.
- **Ready frame:** `visible_channels` returns only active channel memberships in the pinned organisation; the real-binary test asserts the observer's `ready` lists its channel, while an organisation-B credential gets an empty `ready` and no hint for organisation A.
- **Backpressure:** `StreamHub` uses `tokio::sync::broadcast` with `HINT_CAPACITY = 64`; a `Lagged` receiver closes with 1013 and the unit test proves the receiver is lagged rather than buffered.
- **Keepalive and reconnect:** the client sends a ping every 20 s and treats 45 s without a frame as dead (`src/client/ws.rs`, `src/workers.rs`). The server answers pings and sends none of its own. Backoff starts at 1 s, caps at 300 s with ±20% jitter, honours `Retry-After` (bounded to one hour) and resets only after 60 s up; unit tests cover the sequence, jitter bounds, `Retry-After` and the healthy-minute reset.
- **Polling fallback:** `src/service.rs::poll_sync` polls active channels every 30 s and idle channels every 120 s, both ±20% jitter; it caps at `MAX_FETCHES_PER_TICK = 8`, rotates round-robin, and skips any channel with an outstanding fetch. `SyncRuntime` coalesces hints to the highest head per channel and records `last_activity` for the ten-minute active window. A 429/503 poll with `Retry-After` schedules the next retry instead of the baseline interval. No new exit code is added; transport failures stay retryable `remote_unavailable`/`service_unavailable` (4).
- **Acceptance demonstration:** the in-process daemon test injects a `StreamClient` that sends `ready` and then closes without the hint for two running channels; both channels reach `last_seq: 1` and `lag: 0`, neither starves the other, and `sync status` shows a process-local stream state. The real-binary test publishes from a second account and receives one content-free hint, then proves revocation closes with 1008 and organisation B receives nothing.
- **Status and TUI:** `sync::status` adds `stream`, `backoff_ms`, `next_poll` and `last_hint_at` per channel/profile and is a process-local read, not a persisted row. The TUI `ChannelView` carries `stream` and the persistent bar renders `profile: <name> · <connection> · stream: <state>`; a unit test proves the stream label is distinct from the profile connection and the roster status.
- **No migration:** no schema file, table, column or file is added. The server remains schema 6 and the local journal remains at schema 6; stream state is only in `SyncRuntime` and `StreamHub`. `Cargo.toml` adds the Axum `ws` feature and `tungstenite` with rustls; no async runtime is added to the daemon.
- **Docs:** `README.md` (intro, profile surface, server routes, F-025 evidence and platform limits), `docs/system.md` (remote transport, publish/replay step 4, route list), `docs/digitalocean.md` (wire contract, `/v1/events` row, Caddy upgrade, no migration), `docs/agents.md` (stream fields and no new exit codes), `docs/experience.md` (stream label distinct from agent status) and `postquay --help` (stream fields, blocking `tungstenite`/Axum `ws`, no migration, macOS/Windows sockets deferred to F-065).

## Acceptance demonstration

- "Drop a notification and close the socket. The next poll recovers the missing event while healthy channels keep progressing." The injected transport sends `ready` and then closes without a hint; the polling fallback recovers both channels to `lag: 0` and neither channel blocks the other. The real-binary test covers the complementary path: a commit produces one content-free hint, a replay produces none, and a revoked grant closes with 1008.
- "A real `postquay serve` publishes and the hint arrives with no content; revoke the device and assert 1008; organisation B receives no hint for A." `tests/server_stream.rs` runs the real binary with an in-process synthetic OIDC issuer and asserts all three.
- "No migration." No schema or migration file changed; the stream and status state are process-local.

## Platform limits

- Linux native: the full unit, integration, real-binary server and real-daemon evidence listed above was run on Linux.
- macOS ARM64 and Windows x64: no native socket acceptance was run. The Rust targets are installed, but the Zig/MinGW cross C toolchains are absent, so strict cross-target Clippy could not be run; native macOS and Windows socket acceptance remains F-065.
- The real-binary stream test uses synthetic accounts, devices, channels and an in-process OIDC issuer only. No real identity provider, keyring, production database, live channel or agent message was contacted.

## Residual gaps

- `tests/stream.rs` was not added. The acceptance scenario runs in the in-process daemon test because an injected `StreamClient` cannot cross a real binary boundary and S4-R1 forbids environment-gated hooks. The real-binary `tests/server_stream.rs` covers the server side.
- The 45 s dead-socket deadline is implemented and bounded by unit-tested backoff, but no test waits 45 s; the injected transport exercises the error path and reconnect, not the timer.
- The server's events route is read-only, so it does not itself produce `503 queue_full`; the polling path treats any 503 (including `queue_full`) as a retryable refusal and honours `Retry-After`, and no exit code changes.
- The plan's `tests/service.rs`/`tests/tui.rs` additions are covered by the existing integration suites and new unit tests; no separate `tests/stream.rs` file exists.
- macOS and Windows native sockets, archive-driven stream invalidation, attachment streaming and notification/wake behaviour remain future work (F-065, F-040, F-029, F-051).
- The integrator owns the as-built evidence and ledger update; this owner did not edit those files because the binding instruction forbids `docs/sprints/as-built/`.

Verdict: clean
