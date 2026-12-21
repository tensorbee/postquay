# F-019 working review, pass 1 (owner deepseek)

Reviewed the F-019 working tree against `03d2e54` (F-018 integrated) and the approved
[F-019 plan](../plans/F-019-design.md) and binding rulings R1–R12 in
[S03 design rulings](../plans/S03-design-rulings.md). The review covers the new
`src/client/` and `src/server/auth/` trees, `src/profiles.rs`, `src/schema_002.sql`,
`src/server/schema/002_auth.sql`, `src/server/error.rs`, the changes to
`src/{cli,service,journal,main}.rs`, `src/server/{config,db,http,migrate,mod}.rs`,
`tests/{auth,credential_store,journal_schema,server,service}.rs`,
`tests/support/` and `tests/fixtures/`, plus the documentation updates. The two
`docs/sprints/` ledger edits were already present (the coordinator moved F-019 to
in-progress with owner deepseek) and are outside this review.

## Findings

1. **High, server migration ordering: resolved.** `migrate::run` applied every pending
   migration before validating the resulting schema, so a damaged version-1 database
   could gain version-2 objects and a bumped `user_version` before the post-check
   rejected it. The runner now validates the objects expected at the current version
   before applying anything, then validates the full schema after. An incomplete
   version-1 database is refused without modification, and `application_id` is set
   only inside migration 1's transaction. New unit test: `refuses_an_incomplete_version_one_before_migrating`.

2. **High, Windows browser opener: resolved.** The authorize URL carries `&`
   query separators. Launching it through `cmd /C start` could split the URL into
   extra commands. The Windows path now calls
   `rundll32 url.dll,FileProtocolHandler <url>` with the URL as one argument; macOS
   `open`, Linux `xdg-open` and `BROWSER` remain unchanged. Windows target compiles
   under strict Clippy.

3. **High, JWKS discovery SSRF: resolved.** Discovery accepted any `jwks_uri`, the
   fetch followed redirects, and cached keys were returned without checking the
   requested issuer. `discovery()` now requires the discovered issuer to match the
   requested issuer, rejects a `jwks_uri` that is not https (or loopback http) or
   that carries credentials or a fragment, and `UreqFetcher` disables redirects and
   treats any non-200 response as a fetch failure. New tests:
   `requires_the_discovered_issuer_to_match_exactly`, `refuses_an_insecure_jwks_endpoint`,
   `key_endpoints_must_be_secure`.

4. **Medium, transient secret copies: resolved.** The exchange body kept the ID token
   and nonce as plain `String`, and refresh/logout kept the raw JSON alive while the
   parsed secret was queued. `parse_exchange` now produces `Zeroizing` copies and the
   raw `Value` is dropped immediately after parsing; refresh and logout do the same.
   The CLI keeps the browser nonce as a `Zeroizing<String>` clone rather than a plain
   `String`.

5. **Medium, device grant validation: resolved.** The device authorization response
   was only checked for non-empty fields. It is now bounded (`device_code` ≤ 512,
   `user_code` ≤ 64), refuses control characters in the displayed user code, and
   requires secure verification URIs (https or loopback http, no credentials or
   fragment). Unit test: `device_grants_require_secure_control_free_values`.

6. **Medium, device polling evidence: resolved.** The polling states were handled
   inline with no direct test. The response classification is now a pure
   `poll_action` function covering `authorization_pending`, `slow_down`,
   `expired_token`, `access_denied`, a missing token and an unknown error; unit test:
   `device_poll_responses_map_to_the_documented_states`. The live device grant is
   exercised end to end by the disposable Secret Service test.

7. **Medium, server restart evidence: resolved.** The design states that server
   restart keeps credentials in SQLite. A real-binary test now stops the server,
   starts a new process on the same data directory and proves that the existing
   access token still reads `/v1/session` and the refresh secret still rotates:
   `credentials_survive_a_server_restart`.

8. **Low, confirmation refusal evidence: resolved.** The disposable Secret Service
   test now runs a login without `--yes` and with a non-TTY stdin, asserts
   `confirmation_required`, checks that no profile row was saved, and checks that no
   secret appears in stdout/stderr. The successful login, restart, logout and
   re-login follow.

9. **Low, error description: resolved.** `insecure_origin` mentioned only the service
   origin while `validate_issuer` reuses it for a non-loopback http issuer. The
   description now names both the service origin and the identity issuer.

## Acceptance trace

1. **Expiry.** Router unit test
   `an_expired_access_token_is_a_401_token_expired_with_the_injected_clock` builds
   the Axum app in-process with a `FixedClock`, issues a token at t=1000, moves the
   clock to t=2000 and gets 401 `token_expired` from `GET /v1/session`. The real
   binary is also tested with a 1-second access TTL.
2. **Renewal.** `refresh_rotates_credentials_and_reuse_revokes_the_device` proves a
   new access token and rotated refresh secret, the new token works, and the old
   secret triggers `refresh_reuse` with device revocation. Unit tests
   `refresh_rotates_and_the_old_secret_is_rejected` and `refresh_rejects_an_expired_grant`
   cover the transaction and expiry.
3. **Locked storage.** The daemon unit test
   `a_locked_store_fails_closed_for_login_and_logout_without_plaintext` drives
   `login_preflight`, `login_complete` and `profile_logout` through the injected
   lockable `MemoryStore`, proving `credential_store_unavailable`, a compensating
   revocation, no profile row, no stored secret, and honest reporting when the
   compensating logout also fails. The in-memory store tests cover locked and missing
   states with no plaintext fallback. `tests/credential_store.rs` ran here inside a
   disposable `dbus-run-session` with a temporary `gnome-keyring-daemon`; when those
   tools are absent it prints `SKIPPED: no disposable Secret Service` and passes.
4. **Sign-out.** `logout_revokes_after_access_expiry_and_is_idempotent` logs out with
   the refresh secret after access expiry, gets idempotent 200 on a second logout, and
   gets `grant_revoked` on refresh. The real-binary credential-store test proves the
   keyring entry is deleted, the journal row is `signed_out`/`logged_out`, and a
   re-login reuses the same `profile_id` and credential reference.
5. **Test issuer.** `tests/support/oidc.rs` serves discovery, an ES256 JWKS generated
   at test time, an auto-approving authorize endpoint that checks PKCE S256, the
   redirect URI, client ID, state and nonce, a token endpoint that verifies the
   verifier, and the device grant. No real provider, key or user data is used.
6. **Replay.** `replay_is_refused_before_any_credential_write` exchanges the same ID
   token twice, gets 401 `id_token_replayed`, and checks that no second access token
   or credential row was written. Unit tests cover replay inside the skew window and
   refusal before credential write.
7. **Redaction.** `credentials_never_appear_in_logs_or_the_server_database` greps the
   server database and WAL for the access token, refresh secret and compact ID token,
   asserts only 32-byte hashes are stored, and greps the server stderr after a clean
   exit. The real-binary credential-store test greps CLI stdout/stderr, the local
   journal and daemon stderr for the stored secret and both token prefixes. Unit tests
   redact `IssuedCredentials`, `ExchangeBody`, PKCE and device-grant `Debug` output.
8. **Negative cases.** Integration tests cover wrong issuer, wrong audience, wrong
   nonce, absent browser nonce, a different signing key, an unknown `kid` after
   bounded refetch, expired and future ID tokens, JWKS failure as a retryable 503,
   malformed payloads and extra identity fields. Unit tests cover ES256-only
   validation, `alg=none`/HMAC, missing `kid`, `iat`/`nbf`/`exp`, the device-flow
   `iat` rule, the device-flow nonce omission rule, insecure discovery/JWKS endpoints,
   and client profile/origin/issuer validation.

## Recovery, concurrency and stale state

- **Server writes.** One dedicated writer thread owns the connection; exchange,
  refresh and logout each run in one `BEGIN IMMEDIATE` transaction. The replay row,
  account, device, refresh credential and access token commit together or not at all.
  Refresh rotation consumes the old credential and inserts the replacement in the
  same transaction; presenting a consumed or revoked secret revokes the device before
  returning `refresh_reuse`/`grant_revoked`. A failed exchange leaves every auth table
  empty (unit test). Restart reuses the SQLite rows, proven by the new restart test.
- **Daemon.** One accept loop handles one connection at a time, so the journal has a
  single writer and the in-memory preflight/runtime maps are not raced. A preflight
  authorises one completion for the same normalised origin within 600 seconds and is
  removed on success or expiry. A signed-in row is refused; a signed-out row keeps its
  `profile_id` so `credential_ref = postquay/<profile_id>` remains true. A credential
  store failure after exchange attempts a logout and reports honestly if revocation
  fails; a journal failure after storing deletes the credential and attempts a
  revocation. Startup restore skips the store when there is no profile row, marks
  locked/missing stores `locked`, and marks a missing secret `reauth_required` without
  failing the daemon.
- **Migrations.** Local schema 2 and server schema 2 each run in one transaction and
  set `user_version` inside it. Both refuse a newer schema, a nonempty unversioned
  database, a foreign server `application_id` and an incomplete current schema before
  changing anything. The checked-in schema-1 journal fixture upgrades in place and
  stays at version 2 across two service restarts with no `profiles.json` or sidecar.
- **Stale state.** Access tokens are memory-only in the daemon and reload as absent
  after restart while the refresh secret is re-read from the store; server credentials
  persist. Preflight entries expire. Re-login over a signed-out row reuses its ID.

## Retests

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 337 distinct tests pass (243 unit, 12 auth, 10 cli,
  1 credential_store executed twice as parent and disposable child, 2 journal_schema,
  10 lifecycle, 12 server, 27 service, 13 session, 7 tui), 338 executions, 0 failed.
- `python3 scripts/verify.py`: exit 0 (ledger check, skill drift, Python workflow and
  preview tests, formatting, strict Clippy, build, full tests and diff checks).
- `cargo clippy --locked --target x86_64-pc-windows-gnu --all-targets -- -D warnings`:
  pass with the MinGW cross toolchain.
- `cargo clippy --locked --target aarch64-apple-darwin --all-targets -- -D warnings`:
  pass with the Zig/Clang macOS sysroot.
- The disposable Secret Service test ran natively here (`dbus-run-session` and
  `gnome-keyring-daemon` 46.1) and passed, including the confirmation refusal.

## Residual risks and platform limits

- Secrets copied into transient `serde_json::Value` strings, serialized request bodies
  and `ureq` response buffers are not zeroized; primary holders use `Zeroizing`, and
  the persisted surfaces (server DB/WAL, local journal, logs, CLI/daemon output) are
  verified clean. This is a limitation of the JSON/HTTP stack, not a fallback.
- `profile logout` with a missing credential entry cannot revoke the server grant
  because no refresh secret is available; it marks the local row `logged_out`. The
  grant expires after its 30-day lifetime or is revoked on reuse.
- F-019 issues org-less credentials. F-020 migration 003 drops them and forces
  re-login; tenant isolation, admin bootstrap, invitations, `profile list`, the TUI
  profile bar and remote send are not claimed here.
- The client refresh-on-401 helper is deferred to F-023 because F-019 exposes no
  authenticated client data call; rotation, reuse and revocation semantics are covered
  by the server tests.
- Linux is the only natively exercised platform. macOS ARM64 and Windows x64 compile
  and pass strict cross-target Clippy, but native server, Keychain/Credential Manager
  and browser checks are deferred to F-065. No real identity provider, real keyring
  outside the disposable Secret Service, real credentials or real hosts were used.

Verdict: clean
