# F-025 working review, pass 2 (coordinator)

Reviewer: Claude (coordinator). Reviewed: uncommitted working tree on sprint/s04 over 039ff5a (DeepSeek pass 1), including src/server/stream.rs, src/client/ws.rs and tests/server_stream.rs, and the changes to src/workers.rs, src/service.rs, src/sync.rs, src/server/messages.rs, Cargo.toml and Cargo.lock.

## Scope

- The F-025 acceptance text and the approved plan .claude/plans/F-025-design.md.
- The full diff, concentrating on socket lifetime and authorisation, server cost per hint, the blocking behaviour of the worker, frame bounds and the reconnect policy.

## Sound

- Hints are published only after the message transaction commits, and carry `{channel_id, head_seq, generation}` only.
- The bearer token travels in the handshake header, never in the query.
- The server subscribes before computing `ready`, and a lagging subscriber is closed with 1013, never buffered.
- The client parser rejects hints that carry extra fields.
- Reconnects use capped exponential backoff with jitter, and honour `Retry-After`.
- There are no server-initiated pings. The client pings every 20 s and drops a dead socket after 45 s.
- Polling stays as the fallback, at 30 s for active channels and 120 s for idle ones.
- tests/server_stream.rs proves, against the real server:
  - content-free hints;
  - a 1008 close when the grant lapses;
  - no hint crosses into organisation B.
- Cross-target Clippy passes for Windows and macOS when run with the Zig wrappers. I re-ran it, because pass 1 reported it as not run.

## Findings

### High 1: an open socket outlives its access token and is rechecked only when a hint arrives

`handle_socket` authorises once, at the upgrade. The socket then remains open indefinitely, even after:
- `AuthContext.expires_at` has passed;
- the access token has been revoked, by logout, refresh-family revocation or device revocation;
- or the organisation membership has ended.

`recheck` runs only when a hint for some channel arrives. A socket on a quiet server is therefore never re-authorised, and a revoked credential keeps receiving channel IDs and sequence numbers for every hint.

Fix:
- Close the socket with 1008 at `expires_at`. The client already reconnects with a refreshed token.
- Add a periodic re-authorisation timer, every 30 s, inside the `select!` loop.
- Make that recheck include the access token row: not revoked and not expired, looked up by its credential. Reuse whatever the Tenant extractor checks.
- Add tests against the real server for each case:
  - a revoked access token or logout closes the socket within the recheck window, with no hint needed;
  - an expired token closes the socket. Use an injected short access TTL in the server config, if one already exists, rather than an environment hook.

### Medium 2: every socket opens a database connection for every hint, from every organisation

Every hint goes to every subscriber on the server. Each subscriber then calls `spawn_blocking` and opens a new reader connection (`open_reader`) to run `recheck`, even when the hint is for another organisation's channel. The cost is therefore sockets × all hints server-wide, in SQLite opens and blocking-pool tasks. With 64 hints of capacity, this also makes the lag close (1013) more likely under ordinary load.

Fix:
- Carry the `org_id` in the internal `Hint`, but never serialize it into the frame. Drop other organisations' hints before doing any I/O.
- Keep one reader connection per socket, and a set of the socket's visible channels refreshed on the periodic recheck from High 1. Filter hints against that set in memory.
- Keep the write-time recheck for a channel in that set only if it stays cheap, or rely on the periodic refresh.
- Add a unit test that a hint for another organisation does no database work. The internal filter function can take an injected counter.

### Medium 3: the WebSocket connect can block the worker for minutes

`TungsteniteStreamClient::connect` calls `tungstenite::connect`, which uses the OS TCP connect timeout (often minutes) and a blocking TLS and WebSocket handshake with no read timeout. It runs on the profile worker thread, so a server that drops packets freezes every publish, receipt and fetch for that profile. Those calls then miss their deferred budgets (S4-R9).

There is also no bound on incoming messages: tungstenite's default maximum message size is 64 MiB.

Fix:
- Connect with `TcpStream::connect_timeout`, 10 s per resolved address.
- Set 10 s read and write timeouts for the handshake.
- Run the handshake with `tungstenite::client_tls_with_config`, keeping rustls and webpki roots, then switch to the short poll timeout.
- Set `WebSocketConfig` `max_message_size` and `max_frame_size` to 256 KiB.
- Add a test that a listener which accepts but never answers the handshake returns within about 10 s and leaves the worker serving jobs.

### Medium 4: a `ready` frame with more than 100 channels causes endless reconnects

The client rejects a `ready` frame of more than `MAX_READY_CHANNELS` (100) entries with `InvalidResponse`. The server sends every visible channel, without a cap. An account in more than 100 channels therefore connects, fails, backs off and reconnects forever, and never receives a hint.

Fix:
- Do not treat an oversized `ready` as an error. Bound it by the 256 KiB frame limit from Medium 3.
- Let the client accept any count within that limit, and schedule fetches only for its own running channels, at `MAX_FETCHES_PER_TICK` per tick.
- Alternatively, make the server send `ready` in chunks. Either way, add a test with 150 channels.

### Low 5: a 1008 close retries like an ordinary network failure

A socket closed with 1008, meaning a lapsed grant or membership, reconnects on the ordinary backoff. The plan says that a 401 or locked store pauses only that profile (F-022).

Fix:
- Map a 1008 close, and a 401 or 403 on the upgrade, to the profile's reauth or paused handling, through the existing worker status path.
- Do not reconnect until the status changes, while polling continues under the existing rules.
- Add a unit test.

### Low 6: stream code runs outside `catch_unwind`

Every job runs inside `catch_unwind`, but the socket polling in `run_worker` does not. A panic in frame handling therefore kills the worker thread. Wrap the stream poll, ping and connect in `catch_unwind`, and on a panic drop the stream and schedule a reconnect.

## Verdict

Verdict: changes requested
