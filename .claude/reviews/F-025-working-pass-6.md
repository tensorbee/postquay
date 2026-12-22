# F-025 working review, pass 6 (Claude microscope)

Scope: DeepSeek fix pass 5 against the pass 4 findings.

## Pass 4 findings

1. **High, token expiry paused the profile. Fixed.**
   - **Server:** the server now closes with `CLOSE_TOKEN_EXPIRED` (4001) in three cases: the expiry timer fires, the 30 s recheck returns `SocketState::TokenExpired`, or a hint recheck returns `Recheck::Expired`. Revocation and lapse keep 1008.
   - **Client:** `close_failure` maps 4001 to `StreamFailure::TokenExpired`.
   - **Worker:** on that failure, the worker clears the cached access token and reconnects at the first backoff rung with no `StreamAuth` event. A failed refresh pauses the profile through the Auth path.
   - **Tests:** `a_token_expiry_close_refreshes_and_reconnects_without_pausing` and `a_token_expiry_that_cannot_refresh_pauses_the_profile` cover both outcomes. The real-binary expiry test expects 4001, and the logout test expects 1008.
2. **Low, 30 s visibility gap. Documented** in docs/system.md.

## Residual (accepted)

A server whose fresh tokens expire at once, for example with a zero TTL, would make the client reconnect at the first rung on every refresh. The refresh rate bounds this. It needs a misconfiguration and does not block.

## Checks I re-ran

- `python3 scripts/verify.py`: exit 0, 622 test result lines passed, 0 failed.
- Windows x86_64 and macOS aarch64 strict Clippy, with the Zig wrappers: pass.

Verdict: clean
