# F-019 working review, pass 4 (coordinator)

I re-reviewed DeepSeek's pass 3 fixes over 03d2e54 against my pass 2 findings.

## Findings

1. **Medium, ID-token replay via signature malleability: resolved.** `validate_id_token` now hashes the JWS signing input, the bytes before the final `.`.
   - **Unit test:** `refuses_a_replay_after_es256_signature_malleability` re-encodes the token with `(r, n - s)` and first asserts that the complementary signature does verify, which confirms the original issue was real. It then asserts that both forms give the same replay key and that the second exchange is refused.
   - **Real-HTTP test:** `tests/auth.rs::replay_of_a_malleated_signature_is_refused_without_writing_credentials` gets `id_token_replayed`, and no new account, device, refresh or access row is written.
2. **Medium, re-enrolment reusing the device: resolved.** `login_preflight` returns the earlier `device_id` only for a signed-out row with the same name and the same origin, and `cli::login` presents it as `device.device_id`. The server still decides whether to reuse it.
   - **Real-HTTP test:** `reenrolment_reuses_a_presented_device_and_replaces_a_revoked_one` covers both reuse and the revoked case.
   - **Service test:** `login_preflight_offers_the_previous_device_only_for_the_same_origin` covers the origin check.
3. **Low, the verified subject: resolved.** The exchange returns the subject in the account block, and the daemon persists it in `profiles.subject`. Tests assert it.

## Coordinator retests (Linux)

- `cargo fmt --check` and `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 342 test runs (341 distinct tests), 0 failed:
  - 245 unit, 14 auth, 10 cli, 2 credential_store (the disposable Secret Service ran natively), 2 journal_schema, 10 lifecycle, 12 server, 27 service, 13 session and 7 tui.
- `.venv/bin/python scripts/verify.py`: exit 0.

## Residual limits

These are unchanged and recorded in pass 3:

- Transient in-memory copies of secrets are not zeroised.
- Logout cannot revoke a grant whose credential is missing.
- F-020 drops the grants issued without an organisation.
- Refresh on a 401 response is deferred to F-023.
- Native macOS and Windows acceptance is in F-065.

Verdict: clean
