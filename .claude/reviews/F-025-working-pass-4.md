# F-025 working review, pass 4 (Claude microscope)

Scope: DeepSeek fix pass 3 against the pass 2 findings. I checked the code in
`src/server/stream.rs`, `src/client/ws.rs` and `src/workers.rs`.

## Pass 2 findings

All six are fixed:

1. **High, socket lifetime.** The socket now closes at expiry, and a 30 s recheck covers the token, device and membership. Real-binary tests cover expiry and logout.
2. **Medium, per-hint cost.** An `org_id` and visible-set prefilter runs before any database work, and one reader is kept per socket.
3. **Medium, unbounded connect.** Fixed with `connect_timeout`, handshake timeouts and a 256 KiB cap on messages and frames.
4. **Medium, large `ready` frame.** `ready` is chunked at 100 channels, and the client accepts any number of chunks.
5. **Low, auth close.** A 401 or 403 on the upgrade, or a 1008 close, now pauses the profile, after exactly one refresh on the upgrade.
6. **Low, panics.** Connect, poll and ping now run inside `catch_unwind` guards.

## New findings

### High 1: a normal access-token expiry pauses the profile every 15 minutes

At `expires_at`, `handle_socket` closes with `CLOSE_POLICY` (1008, reason "token_expired"). When the 30 s recheck finds the token expired, it also closes with 1008. The client (`TungsteniteTransport::poll`, `Message::Close`) maps every 1008 to `StreamFailure::Auth { code: "membership_lapsed" }`. The worker then emits `StreamAuth` and pauses the profile until a new login.

`DEFAULT_ACCESS_TOKEN_TTL_SECONDS` is 900, so every streaming profile pauses after at most 15 minutes, even though its refresh token is still valid. The normal refresh path is never tried. The pass 3 daemon test injects a 1008 and checks that the profile pauses, so it does not catch this. No test covers the expiry path from start to finish.

Required fix:

- **Server:** close for access-token expiry with a separate application close code, `CLOSE_TOKEN_EXPIRED` = 4001, reason "token_expired".
  - Use it for the expiry timer.
  - Use it for any recheck where `lookup_context` returns `AuthError::TokenExpired`. Split this out of `socket_state` and `recheck`, for example as a `Recheck::Expired` or a `SocketState` enum.
  - Revocation, a revoked device or grant, a disabled membership, and an account, device or organisation mismatch stay on 1008.
- **Client:** treat 4001 as a transport-class event that needs a new token.
  - Clear the cached access token and reconnect promptly. Use the first rung of backoff or less, and do not grow the backoff.
  - Reconnect through `open_stream`, so `acquire_token` refreshes the token.
  - Pause only if that refresh fails with an auth failure. A refresh that fails because the service is unavailable stays on the normal retry path.
  - Do not emit `StreamAuth` on 4001.
- **Optional:** the client may also reconnect proactively shortly before its token's known expiry. The server close alone is enough.
- **Tests:**
  - A server unit test: the expiry timer and an expired-token recheck close with 4001, and a revoked token still closes with 1008.
  - Update the real-binary `an_expired_access_token_closes_the_socket_without_a_hint` test to expect 4001. The logout test keeps 1008.
  - A worker test with an injected transport: a 4001 close means one token refresh, a reconnect, no `StreamAuth` event and no pause, and backoff stays at the first rung.
  - A worker test: a 4001 close followed by a refresh that fails with `ReauthRequired` pauses the profile.
  - A worker test: a 1008 close still pauses.
- **Docs:** update README, docs/system.md and docs/agents.md where they describe the expiry close. Expiry is a quiet reconnect, and only a lapse pauses the profile.

### Low 2: a channel joined after connect gets no hints for up to 30 s

`visible` is refreshed only on the 30 s recheck, so a newly joined channel's hints are dropped until then. The polling fallback still delivers its messages, so this is acceptable. Document it in docs/system.md as a known bound, at most `REAUTH_INTERVAL`. No code change is required.

## Checks I re-ran

None beyond reading the code. I will rerun verify and cross clippy on the next pass.

Verdict: changes requested
