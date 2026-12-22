# F-019, Sign-in and device credentials

## Scope

S03 private self-hosted server. Depends on F-013 and F-018. Adds configurable OIDC sign-in, browser and device flows, server-issued opaque credentials, refresh rotation, logout, the OS credential store and local journal schema 2 (profiles). Does not claim the story or edit ledgers.

Follow [docs/system.md](../docs/system.md) § Remote transport and sign-in, § Identity and routing, § Agent attribution and § Durable records; [docs/experience.md](../docs/experience.md) § First launch and § Who is running each agent; [docs/agents.md](../docs/agents.md) § Operator workflow and § Portable command surface; [docs/digitalocean.md](../docs/digitalocean.md) § Deployment boundary and § Proposed wire contract. Apply `.claude/skills/message-integrity.md`, `risk-routing.md`, `storage-lifecycle.md` and `voice-rules.md`.

Affected paths:

- new `src/server/auth/{mod,config,oidc,jwks,tokens,extractor}.rs` and `src/server/schema/002_auth.sql`
- `src/server/http.rs` (`ROUTES`), `src/server/error.rs`
- new `src/client/{mod,http,oidc,credential}.rs`
- `src/cli.rs`, `src/service.rs`, `src/journal.rs`, new `src/schema_002.sql`, `src/profiles.rs`, `src/domain.rs`, `src/main.rs`
- `Cargo.toml`/`Cargo.lock` (`ureq` + rustls, `keyring`, `jsonwebtoken`, `rand`, `base64`, `url`, `zeroize`; dev `p256`)
- `tests/auth.rs`, `tests/support/oidc.rs`, `tests/service.rs`, `tests/credential_store.rs`, `tests/journal_schema.rs`

Local schema ownership is serial: F-019 owns schema 2 (profiles); F-022 owns schema 3 (`channels.profile_id`, `channels.remote_channel_id`, scoped name indexes, `memberships.visible_from_seq`); F-064 owns schema 4 (message attribution snapshots).

Exclusions: organisations, memberships, roles, tenant checks, admin bootstrap and device-revoke administration (F-020); invitations (F-021); `profile list`, profile workers, TUI profile bar and the channel registry (F-022); remote message send (F-023); attribution snapshots (F-064); real identity providers, real keyrings in automated tests, production secrets, TLS/Caddy and deployment.

## Design

**Server config.** Extend `[auth]`: `issuer` (required, https except loopback when `allow_loopback_issuer = true`), `client_id`, `scopes` (default `["openid","profile","email"]`), `device_code = false`, `access_token_ttl_seconds = 900`, `refresh_token_ttl_seconds = 2592000` (30 days), `jwks_cache_seconds = 300`, `clock_skew_seconds = 60`. This is a public PKCE client: no client secret. Discovery comes from `<issuer>/.well-known/openid-configuration`; the discovered `issuer` must equal the configured issuer exactly.

**ID-token validation.** JWKS is fetched from the discovered `jwks_uri`, cached, and refetched on an unknown `kid` (at most two refetches per validation, 10 s timeout, 1 MiB cap); refetch failure → 503 `jwks_unavailable`. Allow ES256 only; reject `alg=none` and HMAC. Require exact `iss`, `aud = client_id` (string or array containing it), `exp`/`nbf`/`iat` within `clock_skew_seconds`, a non-empty `sub`, and nonce echo for the browser flow. Device flow may omit `nonce` only when `flow="device"` and `device_code` is enabled; `iat` must then be within 5 minutes. ID tokens larger than 16 KiB are rejected. Replay is refused through `exchanged_id_tokens`: hash the compact ID token and insert `(token_hash, expires_at)` in the same transaction as credential issue; a duplicate returns 401 `id_token_replayed` before any credential write.

**Server schema 002.** One transaction, `user_version = 2`, `application_id` unchanged:

- `accounts(account_id TEXT PK CHECK(length=36), issuer TEXT NOT NULL, subject TEXT NOT NULL, username TEXT, created_at, updated_at, UNIQUE(issuer,subject)) STRICT`
- `devices(device_id TEXT PK CHECK(length=36), account_id TEXT NOT NULL REFERENCES accounts, hostname_label TEXT NOT NULL, platform TEXT, created_at, updated_at, last_seen_at, revoked_at TEXT) STRICT`
- `refresh_credentials(grant_id TEXT PK, device_id TEXT NOT NULL REFERENCES devices, account_id TEXT NOT NULL REFERENCES accounts, refresh_hash BLOB NOT NULL CHECK(length=32) UNIQUE, issued_at, expires_at, consumed_at, revoked_at, replaced_by TEXT) STRICT`
- `access_tokens(token_hash BLOB PK CHECK(length=32), account_id TEXT NOT NULL, device_id TEXT NOT NULL, grant_id TEXT NOT NULL, issued_at, expires_at, revoked_at TEXT) STRICT`
- `exchanged_id_tokens(token_hash BLOB PK CHECK(length=32), expires_at TEXT NOT NULL) STRICT`
- indexes on `accounts(issuer,subject)`, `devices(account_id)`, `refresh_credentials(device_id,revoked_at)`, `access_tokens(device_id,expires_at)`.

No `org_id` in F-019. F-020 migration 003 recreates `refresh_credentials` and `access_tokens` with `org_id NOT NULL` and drops existing credentials; operators re-login (documented). Forward-only; rollback requires the pre-migration database copy.

**Routes and auth classes.** `ROUTES` classes are `Public` (`/livez`, `/readyz`), `PreAuth` (`GET /v1/auth/config`, `POST /v1/auth/exchange`, `/v1/auth/refresh`, `/v1/auth/logout`) and `Tenant` (`GET /v1/session`). `PreAuth` needs no token; `Tenant` requires the extractor. F-019's extractor returns `SessionContext {account_id, device_id, grant_id, expires_at}` with no organisation field; F-020 replaces it with `AuthContext` carrying a mandatory org. No `Option<OrgContext>` exists at any stage. A route-table test asserts every non-health route is `PreAuth` or `Tenant` and every `Tenant` route requires the extractor.

**Endpoints.**

- `GET /v1/auth/config` (PreAuth) returns `{issuer, client_id, scopes, device_code}`; no secrets or tenant data.
- `POST /v1/auth/exchange` (PreAuth) accepts `{id_token, flow, nonce?, organisation_id?, device:{hostname_label, platform, device_id?}}`. It validates the token and replay, upserts the account by `(issuer, subject)` (including a pre-provisioned account from F-020's admin add), resolves or creates the device, and issues an access token and a refresh secret in one `BEGIN IMMEDIATE`. It returns `{account, device, access_token, access_expires_at, refresh_secret, refresh_expires_at, organisation_id?}`. Body fields `account_id`, `username`, `role` and other identity values are rejected with 400 `invalid_payload`.
- `POST /v1/auth/refresh` (PreAuth) accepts `{refresh_secret}`, consumes the old credential and inserts the replacement in one transaction. Presenting a consumed or revoked secret revokes every active credential and access token for that device and returns 401 `refresh_reuse`.
- `POST /v1/auth/logout` (PreAuth) accepts `{refresh_secret}`, so it works after access expiry; it revokes that device's credentials (F-020 scopes revocation to the pinned organisation) and returns `{revoked:true}`. An already-revoked secret is idempotent 200; an unknown secret is 401 `invalid_token`.
- `GET /v1/session` (Tenant) returns `{subject, issuer, account:{account_id,username}, device:{device_id,hostname_label}, expires_at, grant_id}`; F-020 adds org and role.

Exchange accepts optional `organisation_id` for forward compatibility, but with no membership tables F-019 issues org-less credentials; the login confirmation shows it as requested, not verified, and F-020 implements membership resolution (403 `org_membership_required`, 400 `organisation_required`). Tokens are 32 random bytes, base64url, prefixed `pqa_`/`pqr_`; only SHA-256 hashes are stored. Access tokens live 900 s; refresh secrets 30 days.

**Client login.** `postquay login --profile NAME --origin URL [--organisation ID] [--device-code] [--yes]`.

- Profile names follow [docs/experience.md](../docs/experience.md) § First launch: 1–32 lowercase ASCII letters, digits and interior hyphens, starting with a letter. The origin must be https except loopback.
- `login` first sends `login_preflight` to the daemon; a missing or locked credential store fails `credential_store_unavailable` before any browser flow.
- It discovers `GET /v1/auth/config`, then uses browser authorization code + PKCE S256 with random `state`, `nonce` and verifier, the exact loopback callback `http://127.0.0.1:<port>/callback`, and respects `BROWSER` for opening the URL (tests set it to a no-op and drive authorize over HTTP).
- With `--device-code`, when the server advertises it, it uses the device authorization grant, handling `authorization_pending`, `slow_down`, `expired_token` and `access_denied`.
- It posts the ID token to `POST /v1/auth/exchange`, suggests the short OS hostname as the device label, then shows the verified account, origin, device label and the requested organisation, and requires TTY confirmation or `--yes` before saving.
- It hands profile metadata, the refresh secret and the access token to the daemon over the existing private IPC (`login_complete`). The CLI prints only a sanitized envelope and zeroizes secret copies.
- Client HTTP is blocking `ureq` with rustls on a worker thread; https is required except loopback origins.

**Daemon, credential store and local schema 2.**

- `CredentialStore` (`store`, `load`, `delete`, `status`) is injected into daemon state: a native `keyring` backend (macOS Keychain, Windows Credential Manager, Linux Secret Service) and an in-memory test backend that can be locked. No environment variable selects the backend. A locked or missing store fails closed with `credential_store_unavailable`, never a plaintext fallback.
- The daemon is the only journal writer. `login_complete` writes the profile row in one transaction and stores the refresh secret under `credential_ref = postquay/<profile_id>`; access tokens live in memory only.
- Local schema 2 is one migration 1→2 in one transaction, `user_version = 2`; it refuses newer, unversioned nonempty and incomplete v2, with an upgrade test from a real schema-1 journal. `profiles(profile_id PK CHECK(length=36), name TEXT NOT NULL UNIQUE, origin TEXT NOT NULL, organisation_id TEXT, organisation_name TEXT, subject TEXT, account_id TEXT, device_id TEXT, credential_ref TEXT, desired_state TEXT NOT NULL DEFAULT 'signed_out' CHECK(desired_state IN ('signed_in','signed_out')), observed_state TEXT NOT NULL DEFAULT 'signed_out' CHECK(observed_state IN ('signed_out','connected','offline','reauth_required','logged_out','locked')), last_error TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL) STRICT`.
- `credential_ref` is the keyring key, never a secret. There is no `profiles.json` and no sidecar file at any stage. Profile runtime state is in memory; the service thread persists `observed_state`/`last_error` to the journal.
- `profile logout --profile NAME` loads the refresh secret, calls `POST /v1/auth/logout`, deletes the credential, stops in-memory state and marks the row `logged_out` (no channels reference `profile_id` until F-022 schema 3). An unreachable server returns retryable `service_unavailable` and keeps the secret; a locked store fails closed. `profile list` stays in F-022.

**IPC contracts.** New local commands `login_preflight {profile, origin}`, `login_complete {profile, origin, issuer, organisation_id?, account, device, refresh_secret, access_token, access_expires_at}` and `profile_logout {profile}`. They are operator-only, reject unknown fields and never echo secrets in errors or logs. `login_preflight` returns `profile_exists` when a row is `signed_in`; `login_complete` is rejected without a successful preflight. Protocol version 1 and bounded request/response limits apply.

**Test issuer.** An in-test Axum OIDC issuer provides discovery, JWKS with an ES256 key generated at test time (`p256`), authorize (PKCE S256, exact loopback redirect, state, nonce), token (PKCE checked), device authorization and device token endpoints. Tests set `BROWSER` to a no-op script that records the URL privately and drive authorize over HTTP. No real provider, real keyring or real user data is used.

**Error codes.** Server: `invalid_request` 400, `invalid_payload` 400, `invalid_token` 401, `token_expired` 401, `nonce_mismatch` 401, `id_token_replayed` 401, `refresh_reuse` 401, `grant_revoked` 401, `payload_too_large` 413, `jwks_unavailable` 503, `internal_error` 500. Client/daemon: `invalid_profile`, `invalid_origin`, `insecure_origin`, `profile_exists`, `oidc_discovery_failed`, `oidc_state_mismatch`, `oidc_timeout`, `oidc_device_flow_denied`, `oidc_device_flow_expired`, `unsupported_device_code`, `credential_store_unavailable`, `service_unavailable`, `unsupported_platform`. Descriptions never include tokens, codes, verifiers, state or nonce.

**Failure behaviour and recovery.** Exchange is one write transaction: replay row, account, device, credential and access token either all commit or none. Refresh rotation is one transaction; a lost response after commit leaves a consumed secret, so the client re-logins rather than retrying (retry triggers `refresh_reuse` and revokes the device). A credential-store write failure after exchange causes the daemon to attempt logout with the refresh secret, then return `credential_store_unavailable`; if revocation also fails, report honestly. A daemon restart loses access tokens but reloads profile rows and reads the refresh secret from the store. Server restart keeps credentials in SQLite. Rollback: stop the daemon and server, restore the pre-migration database copies and run the previous binary; do not downgrade a schema-2 database.

**Acceptance demonstration.**

1. Expiry: a server unit test under `src/server/` injects a fake `Clock`; `GET /v1/session` returns 401 `token_expired`. There is no environment clock seam.
2. Renewal: refresh returns a new access token and a rotated refresh secret; the new token works and the old secret is rejected.
3. Locked storage: an in-process daemon test uses the lockable in-memory store; login, refresh and logout fail `credential_store_unavailable` with no plaintext fallback. A real-binary login test runs only with a disposable Secret Service (`dbus-run-session` + temporary `HOME`/`XDG_*` + `gnome-keyring-daemon --unlock`), Linux only, and prints `SKIPPED: no disposable Secret Service` when unavailable, never silently passing. The ubuntu CI job installs `gnome-keyring` and `dbus`.
4. Sign-out: `POST /v1/auth/logout` with the refresh secret revokes the device's credentials after access expiry; refresh fails `grant_revoked`; the local credential entry is deleted and the profile row is marked `logged_out`.
5. Test issuer: the in-test Axum issuer supplies discovery, JWKS, authorize/token and device endpoints.
6. Replay: the same ID token exchanged twice returns 401 `id_token_replayed` and issues nothing.
7. Credentials never appear in logs or command output: collect CLI/daemon stdout and stderr, server log lines, local journal, server DB and the test credential store; grep for access token, refresh secret, ID token, authorization code, PKCE verifier, state and nonce; the server DB contains only hashes.
8. Also reject wrong `iss`, `aud`, expired/future tokens, bad signature, wrong nonce, unknown `kid` after bounded refetch, a non-https non-loopback origin, and a device-flow nonce omission outside `flow="device"`.

**Platform matrix.** Linux is the pilot target: native server auth endpoints, test-issuer browser and device flows, the in-memory locked store and the opt-in disposable Secret Service check. macOS and Windows must compile and pass unit tests in CI; native Keychain/Credential Manager and browser checks are deferred to F-065 per the operator decision. Automated tests never use the real keyring or a real identity provider.

**Coordinator decisions (settled).**

- Re-enrolment reuses a presented `device_id` only when it belongs to the verified account and is not revoked; otherwise a new device row is created (accepted as proposed).

## Tests

Unit tests in `src/server/auth/`: config validation, discovery exact-issuer check, JWKS cache/unknown-kid bounded refetch; ES256-only validation, `iss`/`aud`/`exp`/`nbf`/`iat`/nonce failures, the device-flow `iat` rule, replay refusal; token hashing/rotation/reuse, device create/lookup, logout revocation, extractor expiry with the fake `Clock`.

Unit tests in `src/client/`: profile/origin validation, PKCE S256 generation, state/nonce handling, browser URL construction; device-flow polling states, credential store locked/missing, refresh-on-401, logout, zeroization of secret copies.

Local schema 2: migrate a checked-in real schema-1 journal fixture, assert profiles empty and `user_version=2`, reopen twice, refuse schema 3/unversioned/incomplete, and a failed migration leaves version 1 intact; assert no `profiles.json` or sidecar is created.

Integration `tests/auth.rs`: real server against the in-test issuer; exchange, session, expiry, refresh, reuse, logout, replay, wrong issuer/audience/nonce/signature, JWKS failure. `tests/service.rs`: `login_preflight`, `login_complete`, `profile_logout` IPC contracts and rejection of secret-bearing fields. `tests/credential_store.rs`: in-memory backend lock/unlock, no plaintext fallback, daemon restart reload. Opt-in Linux Secret Service test as above. Run `cargo test --locked auth`, `cargo test --locked credential`, `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, then `python3 scripts/verify.py`. Record Linux native evidence; macOS/Windows compile/unit only.

## Risks

- Tokens and ID tokens are credentials: redact `Debug`/`Display`, never log bodies, headers, query strings or errors containing them, and zeroize transient copies.
- A locked or missing credential store must fail closed; no plaintext file fallback and no `profiles.json`.
- Refresh rotation makes a lost response unrecoverable by retry; document re-login.
- Reuse detection revokes the device credentials, so a client must not retry a consumed secret.
- ID-token replay must be refused before any credential write, using `exchanged_id_tokens` in the same transaction.
- JWKS discovery is a network dependency; cache bounded and fail 503 rather than accepting an unverified token.
- Clock skew must be bounded and server UTC used for expiry; tests use an injected `Clock`, never an environment seam.
- F-019 issues org-less credentials; F-020 migration 003 drops them and forces re-login. Document this and do not claim tenant isolation here.
- The server DB is separate from the local journal; server schema 002 and local schema 2 are forward-only and rollback requires database copies.
- The test issuer and in-memory store are test-only and must never be reachable in production builds.
- No tenant isolation, admin bootstrap, invitations, profile CLI/TUI or remote send is claimed.

## Documentation

Update [docs/system.md](../docs/system.md) § Remote transport and sign-in with issuer configuration, token lifetimes, refresh rotation, reuse detection, credential-store rules and error codes; § Identity and routing with the `SessionContext` extractor and its F-020 `AuthContext` replacement; § Agent attribution with the device label hand-off to F-064; § Durable records with local schema 2 (profiles, `credential_ref`, no plaintext metadata file) and server schema 002. Update [docs/digitalocean.md](../docs/digitalocean.md) § Deployment boundary and § Proposed wire contract with `/v1/auth/config`, `/v1/auth/exchange`, `/v1/auth/refresh`, `/v1/auth/logout` and `/v1/session`, the auth classes and the no-secrets-in-logs rule. Update [docs/experience.md](../docs/experience.md) § First launch with the verified account/device display, requested organisation and `--device-code`; update [docs/agents.md](../docs/agents.md) § Operator workflow with `login --profile --origin [--organisation] [--device-code] [--yes]`, `profile logout` and the F-022 profile note. Update `README.md` with commands, test-issuer usage, the disposable Secret Service check, platform limits and the no-real-keyring/no-real-provider rule. Record evidence against [docs/hld/16-development-backlog.md](../docs/hld/16-development-backlog.md) § F-019 in `docs/sprints/as-built/S03/F-019.md`, distinguishing in-memory and opt-in native Linux credential-store evidence from deferred macOS/Windows checks.

Approved by Claude as sprint coordinator on 2026-12-21 against the operator decisions and coordinator rulings R1–R12 in [S03 design rulings](S03-design-rulings.md).
