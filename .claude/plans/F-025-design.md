# F-025, WebSocket hints and polling fallback

## Scope

S04 reliable remote messaging, size S. Depends on F-022 (per-profile workers) and F-024 (exclusive cursor and ingest). Runs in parallel with F-026 after F-024 and must not change F-024's durable-feed contract.

Delivers: a `Tenant` WebSocket route that emits content-free change hints for the caller's visible channels only; a per-profile stream owned by the profile worker that multiplexes, coalesces and is single-flight per channel; reconnect with capped jittered backoff and `Retry-After`; a polling fallback at 30 s with jitter for active channels and less often for idle ones, fairly scheduled; and stream state in `sync status`. No migration: S4-R8 assigns server 006 and local 5/6/7 to F-023, F-024 and F-026, so F-025 persists nothing and changes no schema.

Affected paths: `Cargo.toml` (Axum `ws` feature, `tungstenite`), `src/server/http.rs`, new `src/server/stream.rs`, `src/server/mod.rs`, `src/server/db.rs`, `src/server/events.rs`, `src/server/error.rs`; new `src/client/ws.rs`, `src/client/http.rs`, `src/client/mod.rs`, `src/workers.rs`, `src/service.rs`, `src/profiles.rs`, `src/snapshot.rs`, `src/tui.rs`, `src/cli.rs`, `src/domain.rs`; tests `tests/server_stream.rs` (new), `tests/stream.rs` (new), `tests/service.rs`, `tests/tui.rs`.

Explicitly outside: message publish and receipts (F-023), cursor and snapshot repair (F-024), queue consent and uncertain sends (F-026), thread rules (F-027), attachment streaming over the socket (F-029 forbids it; the socket never carries bytes), notification and wake behaviour (F-051), archive-driven stream invalidation (F-040), schema changes (S4-R8 assigns them elsewhere), and native macOS/Windows evidence (F-065).

## Design

**Prior decisions.** docs/system.md § Remote transport and sign-in ("A WebSocket per profile signals changes without transferring attachment bytes"; "Use bounded authenticated HTTP requests for all uploads and downloads"), § Publish and replay step 4 ("On a WebSocket hint, fetch ordered pages … When streaming fails, poll active channels every 30 seconds with jitter and idle channels less often"), § Publish and replay closing paragraph ("Coalesce change hints, back off on failures and enforce per-channel fairness … Cap exponential backoff and honour Retry-After … Keep polls single-flight and coalesce notifications"), § Durable records; docs/digitalocean.md § Proposed wire contract (`GET /v1/events over WSS`, "Use authenticated headers, including the WebSocket opening handshake", "Drop subscriptions when membership lapses", "A dropped notification cannot lose a committed message"), § Deployment boundary (Caddy WebSocket upgrades); docs/experience.md § Terminal specification for the full client (distinguish device connected from agent ready); docs/agents.md § Portable command surface (deferred commands, exit codes).

**Route.** docs/digitalocean.md § Proposed wire contract names `GET /v1/events over WSS`; the brief's `/v1/stream` is not used (resolved decision 1). The route joins `ROUTES` as `Tenant`, so the existing route-table test proves it cannot run without `AuthContext`; the extractor reads the bearer token from the upgrade request headers and never from a query string. Only `GET` and an `Upgrade: websocket` handshake are accepted; anything else is 400 `invalid_request` before any subscription. The socket is per profile because a credential pins one account, device and organisation.

**Hints.** `Hint {channel_id, head_seq, generation}` is content-free and contains no body, subject, label, token or sequence of another organisation. F-025 adds one hint publish to F-023's commit path, after the transaction commits; a hint is a wake-up signal, never the durable record. The brief's `{channel_id, head_seq}` is extended with `generation` so an archive/restore or generation change is noticed without a fetch (resolved decision 3); it still carries no content. A hint for a stopped channel is dropped by the client; its cursor catches up when the channel starts.

**Membership recheck.** On connect the handler resolves the caller's visible channels and sends a `ready {channels: [{channel_id, head_seq}]}` frame so a reconnecting client can fetch immediately. On every hint it re-reads the active organisation membership, device grant and channel membership on a read-only WAL connection before writing the frame; a channel that is no longer visible is skipped, and a caller whose grant or membership lapsed has the socket closed with 1008. This is a read per hint, cheap and bounded, and it satisfies "drop subscriptions when membership lapses" without caching.

**Backpressure.** The broadcast channel is bounded (64 hints). A lagging subscriber is closed rather than fed stale hints: the durable feed is the source of truth, the client reconnects with backoff and fetches from its cursor, so no committed message can be lost. The server never queues per-channel history on the socket.

**Keepalive.** The client sends a WebSocket ping every 20 s and treats 45 s without a pong or data as a dead socket; the server answers pings with pongs. There are no server-initiated pings, so an idle profile does not wake a sleeping laptop. This is deliberately client-driven and portable.

**Client library.** `tungstenite` (blocking, `rustls` TLS) is added for the client and the Axum `ws` feature for the server (resolved decision 2). Justification: the daemon has one standard-library thread per profile and no async runtime, so a blocking client fits the existing `recv_timeout` loop; `rustls` is already in the tree through `ureq`, avoids OpenSSL on Windows and macOS, and keeps the target matrix unchanged. `tokio-tungstenite` is rejected because it would require a second runtime per worker and a cross-runtime hand-off for every hint.

**Worker integration.** The profile worker stays the only owner of network I/O. Its loop becomes: `receiver.recv_timeout(250 ms)` for jobs, then service the socket (non-blocking read, ping timer, backoff timer), then report. A hint is pushed to the service thread over a new per-profile `Sender<WorkerEvent::Hint>` so the service thread, not the worker, schedules the journal-writing fetch; jobs are still answered on their oneshot. A long job (≤30 s HTTP) can delay socket reads; the 20 s ping and 45 s deadline tolerate one job and a reconnect covers the rest.

**Coalescing and single-flight.** Hints for one channel collapse to the highest `head_seq`; while a fetch is outstanding for a channel, further hints only raise the target and no second fetch is submitted. F-024's `FetchEvents` job remains the only fetch path, so the stream changes scheduling, not the ingest contract.

**Reconnect.** Exponential backoff starts at 1 s, doubles to a 300 s cap with ±20% jitter; a 429/503 upgrade or poll response honours `Retry-After` when present; the backoff resets after a connection stays up for 60 s. On reconnect the client sends `ready`-driven fetches for every running channel before resuming hints, so a socket that died mid-hint cannot leave a gap.

**Polling fallback.** When the socket is unavailable the same scheduler polls: active channels (desired running with a binding, or activity within 10 minutes) every 30 s with ±20% jitter, idle channels every 120 s with ±20% jitter (resolved decision 5). At most eight fetches per tick, round-robin across channels, one outstanding fetch per channel. A healthy channel therefore keeps progressing while another is retried; no channel starves another.

**Status.** `sync status` gains `stream` (`connected`, `reconnecting`, `polling`), `backoff_ms`, `next_poll` and `last_hint_at` per profile, and the TUI bar keeps the profile connection label distinct from the agent roster status. These fields are process state read by the local CLI; nothing is persisted, so no schema change follows (S4-R8).

**Errors.** 400 `invalid_request` for a non-upgrade request; 401 for a missing or invalid token at the handshake; 404 is not used on the socket; 1008 close for a lapsed grant or membership; 503 `queue_full` on polling. No new exit codes: transport failures remain retryable `remote_unavailable` (4).

**Failure and recovery.** A closed socket never marks data stale by itself: the last ingested cursor stays authoritative and the UI shows `polling`/`reconnecting`. A dropped hint is recovered by the next poll or reconnect. A worker panic is contained and retried with capped backoff (F-022 ruling R10). No journal write happens on the worker; a failed fetch leaves the cursor unchanged.

**Platform matrix.** Same as S03. The server compiles and unit-tests on all three operating systems; the WebSocket acceptance runs natively on Linux now. The client stream is tested with an injected `StreamClient` on all three, and a real `tungstenite` connection is exercised natively on Linux only; macOS and Windows native checks are F-065. No environment-gated hooks (ruling R1): clock, transport and backoff parameters are injected.

## Tests

**Acceptance demonstration.** "Drop a notification and close the socket. The next poll recovers the missing event while healthy channels keep progressing." With an injected `StreamClient` that delivers one hint, suppresses the next one and then closes, and a fake `RemoteApi` serving two channels: the suppressed message is fetched by the next poll, the second channel's fetch is not blocked by the first, and both end at `lag: 0`. Against a real `postquay serve`, publish from a second account and assert the hint arrives with no content, revoke the device and assert the socket closes with 1008, and assert an organisation-B credential receives no hint for organisation A.

- Server unit tests: hint published only after commit, no hint on a rolled-back transaction, membership recheck skips a revoked channel, 1008 on a lapsed grant, lag closes the socket, and the route table marks the route `Tenant`.
- `tests/server_stream.rs`: real-binary handshake, `ready` frame, hint on publish, close on device revoke, and refusal of an unauthenticated upgrade.
- Client unit tests: coalescing to the highest head, single-flight per channel, backoff sequence with cap and jitter bounds, `Retry-After` honoured, round-robin fairness with eight channels, and active/idle intervals.
- `tests/stream.rs`: the acceptance scenario through a real daemon with an injected transport, including a reconnect that fetches before resuming hints.
- No migration (S4-R8): after the story the server stays at schema 6 and the journal at its S04 version, and the story adds no table, column or file; a test asserts the stream writes nothing but hints and status.
- TUI: `stream`/`polling`/`reconnecting` labels, no content on the socket, `NO_COLOR` and 80×24 unchanged.
- Run focused `cargo test --locked`, Clippy/build on all three targets and `python3 scripts/verify.py`.

## Risks

A socket that carries content would leak bodies and labels and duplicate the durable feed; hints must stay content-free. A hint must never be treated as delivery: only the ingest transaction is authoritative. Caching membership on the socket would keep a revoked device subscribed, so every hint rechecks. A lagging or slow consumer must be closed rather than buffered, or memory and staleness grow. The blocking client must not block the worker's job channel for long; keepalive and reconnect bound that. Adding a dependency and an Axum feature changes the build matrix, so cross-target Clippy must pass before review. The polling scheduler must stay fair and single-flight or one backlog starves a healthy channel. Stream state must stay process-local: persisting it would tempt a schema change, and S4-R8 forbids renumbering the fixed migrations, so the socket remains stateless and `sync status` reads F-024's cursor. Native Windows/macOS sockets remain unverified until F-065.

**Open decisions.** None.

**Resolution record.** 1 documented `GET /v1/events` with no alias — accepted in the S04 accepted-decisions table; 2 blocking `tungstenite` with `rustls` plus Axum's `ws` feature — accepted there; 3 hint `{channel_id, head_seq, generation}` — accepted there; 4 close a lagging subscriber — accepted there; 5 30 s/120 s polling with ±20% jitter and a 300 s cap, eight fetches per tick — accepted there; 6 recheck membership on every hint — accepted there; 7 client-initiated pings — accepted there.

## Documentation

Update docs/system.md § Remote transport and sign-in and § Publish and replay step 4 with the implemented `GET /v1/events` stream, content-free hints, per-hint membership recheck, keepalive, coalescing, backoff and polling cadence. Update docs/digitalocean.md § Proposed wire contract with the route, frame shapes and close codes, and § Deployment boundary with the Caddy upgrade requirement already noted. Update docs/agents.md § Portable command surface with `sync status` stream fields and the unchanged exit codes; docs/experience.md § Terminal specification for the full client with `connected`/`reconnecting`/`polling` labels distinct from agent status. Update `README.md` and `postquay --help` (the dependency note included), record evidence in `docs/sprints/as-built/S04/F-025.md`, state that no migration is added (S4-R8), and state that macOS and Windows native socket evidence is deferred to F-065. Do not change ledger status here.
