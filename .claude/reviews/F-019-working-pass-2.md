# F-019 working review, pass 2 (coordinator)

I reviewed DeepSeek's uncommitted F-019 diff over 03d2e54 against the approved plan, rulings R1, R4, R5, R8, R9 and R10, and pass 1. I read these files in full or by path:

- `src/server/auth/{oidc,tokens}.rs` and `src/server/schema/002_auth.sql`
- `src/schema_002.sql`, `src/client/{mod,oidc}.rs`, and the `login` and `profile` paths in `src/cli.rs` and `src/service.rs`
- `tests/{auth,credential_store,journal_schema}.rs`

I also inspected `tests/fixtures/journal_schema1.sqlite`. It holds the schema only, with no rows and no free pages.

## Retests (Linux)

- `cargo fmt --check` and strict Clippy: pass.
- `cargo test --locked`: 338 executions, 0 failed. The disposable Secret Service test ran natively.
- `.venv/bin/python scripts/verify.py`: exit 0.
- Server logging: only route-level `tracing` events. No token, secret, code or verifier reaches a log statement.

## Findings

1. **Medium: ID-token replay refusal can be bypassed by ECDSA signature malleability.**
   - **Problem:** `validate_id_token` sets `token_hash = SHA-256(compact token)`, and `exchanged_id_tokens` refuses only an identical compact string. An ES256 signature `(r, s)` is equally valid as `(r, n - s)`, and the ring verifier used by `jsonwebtoken` does not require low-S. A captured ID token that has already been exchanged can therefore be re-encoded with the complementary signature and exchanged a second time inside its lifetime.
   - **Fix:** key the replay record on the signed content, not on the encoded signature. Hash the JWS signing input (`base64url(header) "." base64url(payload)`, the bytes before the second `.`). Alternatively, hash a canonical tuple of verified claims (`iss`, `sub`, `aud`, `iat`, `nonce`, plus `jti` when present).
   - **Tests:** add a unit test and a real-HTTP test in `tests/auth.rs`. Each exchanges a token, then presents the same token with `s` replaced by `n - s`; the server must refuse it with the replay error and write no credential rows.
2. **Medium: re-enrolment never reuses the device.**
   - **Problem:** the settled plan decision says re-enrolment reuses a presented `device_id` when it belongs to the verified account and is not revoked. The server supports this (`requested_device_id`), but the client never presents one. `cli::login` builds `device: {hostname_label, platform}` without `device_id`, so a profile that logged out and signs in again creates a fresh device row every time.
   - **Fix:** when `login_preflight` finds an existing signed-out row for the same profile name and the same origin, return its `device_id`. `cli::login` must then send it as `device.device_id`. Whether the server reuses it or creates a new device, the daemon records the `device_id` it receives. A different origin must never present the old `device_id`.
   - **Tests:** add a service-level or real-HTTP test that runs login, logout, then login again on the same profile and origin and gets the same `device_id`. Add one where the old device is revoked server-side first, which must get a new `device_id`.
3. **Low: `profiles.subject` is never recorded.**
   - **Problem:** `login_complete` passes `subject: None`, although the server knows the verified subject. The plan keeps `subject` so that `profile list` and F-020 diagnostics can show the verified identity without a network call.
   - **Fix:** include `subject` (and `issuer`, already known) in the exchange response's account block, or fetch them from `GET /v1/session`. Persist the subject in the profile row. Extend the existing login test to assert it.

Everything else I traced is sound:

- **Token storage and rotation:** opaque prefixed secrets are stored only as SHA-256 hashes. Every write is one `BEGIN IMMEDIATE`. Rotation marks the old grant consumed in the same transaction, and reuse of a consumed secret revokes the device's grants and access tokens before returning.
- **Logout:** logout is idempotent.
- **ID-token checks:** the server accepts only ES256 with a `kid`, and checks issuer and audience. It checks `exp`, `iat` and `nbf` against the bounded skew. The browser flow requires the nonce, and the device flow may omit it only within 5 minutes.
- **Replay table:** the replay table is purged only after the maximum skew.
- **Client sign-in:** PKCE S256 with random state, nonce and verifier; the exact loopback callback; the Windows opener avoids `cmd`.
- **Credential storage:** a locked store fails closed in both preflight and completion, with no plaintext fallback. A credential the daemon cannot store is revoked server-side.
- **Disposable keyring test:** it runs only inside its own `dbus-run-session` and prints the R1 skip line otherwise.

Pass 1's residual limits stand as recorded: no zeroisation of transient copies, F-020 dropping the org-less grants, refresh-on-401 in F-023, and native checks in F-065.

Verdict: changes requested
