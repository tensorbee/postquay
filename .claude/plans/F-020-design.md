# F-020, Organisation and administrator grants

## Scope

S03 private self-hosted server. Depends on F-019; blocks F-021, F-022 and F-064. Server-side tenancy only: no local journal change (local schemas 2, 3 and 4 belong to F-019, F-022 and F-064 per R9) and no client CLI or TUI change.

Affected paths: `src/server/schema/003_tenancy.sql` (new), `src/server/tenancy.rs` (new), `src/server/context.rs` (new: `AuthContext` and route auth classes), `src/server/routes/org.rs` and `src/server/routes/admin.rs` (new), `src/server/router.rs` (`ROUTES`), `src/server/error.rs`, `src/server/writer.rs`, `src/server/config.rs`, `src/server/events.rs` (read the seven actor columns), unit tests under `src/server/` (R1/R2), `tests/server.rs` (extend) and `tests/server_tenancy.rs` (new). No new dependency: `sha2` and `subtle` arrive with F-019 if needed.

Follow docs/system.md § Identity and routing, § Remote transport and sign-in and § Durable records; docs/digitalocean.md § Deployment boundary, § Server data layout and § Proposed wire contract; docs/experience.md § First launch and § Who is running each agent; docs/hld/16-development-backlog.md § S03 and § F-020. Prior decisions: F-018 owns `postquay serve --config PATH`, TOML config, `tracing`, `ROUTES`, `PRAGMA user_version` migrations, the writer thread, `livez`/`readyz` and the readiness line; per R4 its migration 001 already creates `organisations(org_id, name, created_at)`, `channels(channel_id, org_id NOT NULL REFERENCES organisations, head_seq, generation, created_at)` and `events` with the seven nullable attribution columns. F-019 owns OIDC, opaque credentials and the OS credential store; per R4 its migration 002 creates `accounts`, `devices`, `refresh_credentials`, `access_tokens` and `exchanged_id_tokens`. F-013 owns the local IPC boundary and F-017 the operator controls. Platform decision of 2026-12-21: Linux is the native server target; macOS and Windows compile and unit-test in CI; native client checks are F-065. 

Outside this story: channel creation, invitations and team-open membership (F-021); profiles, CLI, TUI and local schemas 2–3 (F-019/F-022); attribution snapshots, roster identity and agent sessions (F-064); archive, purge, retention trimming, org rename/delete, rate limiting, PostgreSQL and deployment.

## Design

**Schema 003.** `003_tenancy.sql` runs in one transaction and sets `PRAGMA user_version = 3`; `application_id` stays `0x50515356`. It creates no `organisations`, `channels` or `events` and no `auth_sessions`: per R4 those exist since 001, the organisation is carried on the credential rows, and 003 only adds:

- `org_memberships(org_id, account_id, role TEXT CHECK(role IN ('admin','member')), kind TEXT CHECK(kind IN ('human','workload')), state TEXT CHECK(state IN ('active','disabled','removed')), created_at, updated_at, PRIMARY KEY(org_id, account_id)) STRICT`, FKs to both parents, partial index on active human admins per org.
- `device_org_grants(grant_id TEXT PRIMARY KEY, device_id, org_id, account_id, state TEXT CHECK(state IN ('active','revoked')), created_at, revoked_at, revoked_by_account_id) STRICT`, partial unique index on `(device_id, org_id)` where `state='active'`; re-granting reactivates that row; revocation history lives in `org_audit`.
- `org_audit(audit_id TEXT PRIMARY KEY, org_id, actor_account_id, action TEXT CHECK(action IN ('bootstrap_admin','member_add','role_change','member_disable','member_remove','device_grant','device_revoke')), target_account_id, target_device_id, created_at) STRICT`, content-free.
- Recreate `refresh_credentials` and `access_tokens` with `org_id TEXT NOT NULL REFERENCES organisations(org_id)` (R4). All pre-003 credentials are dropped, so every client re-logs in once; document this. The org is pinned on the credential row, not on a separate session table.

Forward-only, one transaction per migration; refuse newer, unversioned nonempty and incomplete databases (F-018 runner). Back up `server.sqlite3` before migrating per docs/digitalocean.md § Backup and restore runbook.

**Configuration and bootstrap.** Extend the F-018 TOML config with `public_origin` (https except loopback) and `[[organisations]]` entries with operator-pinned `id` (UUID), `name`, `bootstrap_admin_issuer` and `bootstrap_admin_subject`. No secret on the command line or inline; F-019 secret files remain file references. Validate first: bad UUID, duplicate id, blank name or a non-loopback bind without explicit opt-in is `invalid_config`, printed as the error envelope with exit 2 and no readiness line.

After migration 003 and before the readiness line, run bootstrap in one `BEGIN IMMEDIATE`: create the configured organisation if absent; count its active human admins; if zero, upsert the account by `(issuer, subject)`, upsert an active `admin`/`human` membership and write a `bootstrap_admin` audit row. If one or more active human admins exist, do nothing: bootstrap never demotes, overwrites or awards admin to another account. It is idempotent across restarts and is the documented recovery path when every human admin is disabled or removed (operator decision 3).

**Auth context, route table and tenancy.** One extractor loads the opaque access token (F-019), checks expiry and device state, then reads `access_tokens.org_id` and requires an active `device_org_grants(device_id, org_id)` and an active `org_memberships(org_id, account_id)`, producing `AuthContext { account_id, device_id, credential_id, org: OrgContext { org_id, role, kind } }` (`credential_id` is the auth credential, distinct from F-064's agent session). The organisation is never optional (R5): no `Option<OrgContext>` and no org-less data route. A revoked grant or disabled membership fails on the next request; nothing is cached across requests. Body-supplied `account_id`, `device_id`, `org_id`, `role` or `kind` is rejected; the organisation always comes from the token context.

`ROUTES` is one table of `{method, path_template, auth_class, handler}`; `router.rs` builds Axum by iterating it. Classes are exactly `Public` (`/livez`, `/readyz`), `PreAuth` (`/v1/auth/config`, `/exchange`, `/refresh`, `/logout`) and `Tenant` (everything else, including `/v1/session` and F-021's join-preview and redeem) per R5. A unit test asserts every route outside `Public`/`PreAuth` is `Tenant` and that an unauthenticated call to each `Tenant` route returns 401. Every repository takes `&AuthContext` (or `&OrgContext`) and every SQL predicate includes `org_id = ?`; cross-organisation lookups return the same `not_found` 404 body and status as a random or missing ID, for reads and writes.

**Exchange, refresh and logout.** `POST /v1/auth/exchange` (F-019) accepts optional `organisation_id`. Exactly one active membership resolves automatically; none → 403 `org_membership_required` whose body carries the caller's `issuer` and `subject` (identity, not secret) so an admin can pre-provision them; several without a selection → 400 `organisation_required` listing the eligible `{org_id, name}`. A selection that is not an active membership is refused like no membership. Exchange creates or reactivates the `device_org_grants` row and pins `org_id` on the issued refresh and access rows. Before F-020 lands, F-019 issues org-less credentials; migration 003 makes the org mandatory. Refresh preserves the pinned org; logout revokes the device's credentials for that org (R8). An account may hold memberships and grants in several organisations, but each credential pins exactly one (R5).

**Device grants.** Admin revoke sets `device_org_grants.state='revoked'`, `revoked_at` and audit in the writer transaction; the next request from that device for that organisation fails 401 `device_revoked`, while other grants and profiles keep working. Refresh cannot mint a token for a revoked grant. Reuse detection (F-019) revokes the grant. Revocation is idempotent 204.

**Admin operations and last human administrator.** All admin mutations run through the single writer in one short `BEGIN IMMEDIATE`; targets are resolved with `WHERE org_id = ctx.org_id` and another organisation's ID yields 404 `not_found`. `POST /v1/admin/members` takes `{role, kind}` plus either `{account_id}` (404 `account_not_found` when absent) or `{issuer, subject}`, which creates the account row before first sign-in (R6) → 201; 409 `member_exists`. This is how a second person joins an organisation. `PATCH /v1/admin/members/{account_id}` changes `role` and/or `state`; `DELETE` marks `removed`. Before demoting, disabling or removing an active `admin`/`human`, count the organisation's remaining active human admins in the same transaction; the last one → 409 `last_admin`, nothing changes. Workload admins never count. Writer serialisation makes two concurrent demotions leave exactly one admin and return 409 to the loser.

Endpoint contracts:

| Method and path | Auth | Contract |
|---|---|---|
| `GET /v1/session` | Tenant | `account_id`, `device_id`, `org {id,name,role,kind}`, `expires_at`; no secrets. |
| `GET /v1/org` | Tenant | Caller's `org_id`, `name`, `role`, `kind`; no other organisation. |
| `GET /v1/admin/members` | Tenant admin | Bounded (limit ≤200) list of `account_id`, `role`, `kind`, `state`, `created_at`; org-scoped. |
| `POST /v1/admin/members` | Tenant admin | `{role, kind, account_id}` or `{role, kind, issuer, subject}` → 201; 404 `account_not_found`; 409 `member_exists`. |
| `PATCH /v1/admin/members/{account_id}` | Tenant admin | `{role?, state?}` → 200; 404 cross-tenant/missing; 409 `last_admin`. |
| `DELETE /v1/admin/members/{account_id}` | Tenant admin | Mark `removed` → 204; 404; 409 `last_admin`. |
| `POST /v1/admin/devices/{device_id}/revoke` | Tenant admin | Revoke grant → 204 idempotent; 404 cross-tenant; next request 401 `device_revoked`. |

Error codes: `unauthenticated`/`token_expired` 401 (F-019), `device_revoked` 401, `account_disabled` 403, `org_membership_required` 403 (body includes `issuer` and `subject`), `forbidden` 403 (in-org non-admin), `not_found` 404 (uniform cross-tenant), `account_not_found` 404, `member_exists` 409, `last_admin` 409, `organisation_required` 400 (body lists eligible organisations), `invalid_request` 400, `queue_full` 503 retryable, `unavailable` 503 during migration/bootstrap/shutdown. A non-admin in the same organisation gets 403; a caller from another organisation gets 404, never 403.

**CLI contract.** F-020 adds no client command. F-019's `login --profile NAME --origin URL [--organisation ID] [--device-code] [--yes]` (R8) passes `organisation_id` to exchange; F-022 binds profiles and channel commands. Bootstrap identity values are identity, not secrets, and are never logged beyond the organisation ID.

**Failure, recovery and rollback.** Any error rolls back the whole transaction: no partial membership, audit, grant or credential change. A full writer queue returns 503 `queue_full`; `readyz` is 503 until migrations, bootstrap and the writer are up and during bounded shutdown; the single JSON readiness line (`schema_version: 3`) is printed only after all three are up (R3), and any startup failure prints the error envelope and exits non-zero. A crash during migration leaves `user_version` unchanged and retries on restart. Migrations are forward-only: rollback means stopping the server and restoring the pre-migration `server.sqlite3` from the documented backup; the previous binary refuses schema 3. After 003 every client re-logs in once. Bootstrap is idempotent; a wrong pinned subject is fixed by config only while no active human admin exists, otherwise by another admin or a backup restore. Device revocation is durable and effective before token expiry.

## Tests

Unit tests build the Axum app in-process under `src/server/` with an injected fake `Clock`; no environment-gated hooks exist in the binary (R1). They cover: last-admin guard for demote, disable and remove; workload admin not counted; two-admin serialised race; bootstrap idempotence and recovery when all admins are disabled/removed; device-grant uniqueness and reactivation; org-scoped repositories return none for another org; config validation; route auth-class table (every non-`Public`/`PreAuth` route is `Tenant`); exchange resolution for none/one/several memberships; token expiry and revoked-grant rejection under the fake clock; error-code/status mapping; no token, subject or issuer in log strings.

Integration tests (`tests/server.rs` extended, `tests/server_tenancy.rs`) spawn the real `postquay serve --config` binary with a disposable state directory and `listen = "127.0.0.1:0"`, assert the readiness line appears only after migration 003, bootstrap and the writer, and keep the readiness/SIGTERM/SIGKILL-restart checks in `tests/server.rs` (R2). They use F-019's in-test OIDC issuer and exchange helper; no real provider, keyring or credentials and no `POSTQUAY_TEST_MODE` or credential-store environment seam (R1). They cover two configured organisations with one bootstrap admin and one device each; `/v1/session` org/role; member listing scoped; `POST /v1/admin/members` by `{account_id}` and by `{issuer, subject}` before first sign-in; device revoke then 401 on the next request and on refresh while the other device works; cross-tenant member/device reads and admin writes returning 404 with a body byte-identical to a random UUID; last-admin 409; two concurrent demotions; restart bootstrap no-op; route classes 401/403; and a grep of stdout, stderr, logs and the server database for access/refresh tokens. The disposable Secret Service and the CI install of `gnome-keyring`/`dbus` belong to F-019's real-binary login tests; F-020 needs no credential store.

Acceptance demonstration, clause by clause:

- **Two tenants.** Config creates org A and org B; two accounts sign in; `/v1/session` reports the right org and role; `/v1/admin/members` in A lists only A's members.
- **Exchange resolution.** An account with no membership gets 403 `org_membership_required` with its issuer and subject; with two memberships and no `organisation_id`, 400 `organisation_required` listing both; with a selection the credential pins that org; an admin pre-provisions a second person by `{issuer, subject}` and that person's first sign-in resolves the membership automatically.
- **A revoked device.** Admin revokes device D2; D2's next tenant request and refresh fail 401 `device_revoked`; D1 in the same org and a device in org B remain authorised.
- **Deny cross-tenant reads.** B requests A's member, device and org resources by ID; every response is 404 `not_found`, identical to a random ID, with no row data.
- **Deny cross-tenant writes.** B's admin attempts PATCH/DELETE on A's member and revoke of A's device; all 404 and A's rows are unchanged. `org_id` in a request body is rejected.
- **Protect the last human administrator.** With one active human admin, demote/disable/remove each return 409 `last_admin`; adding a second human admin allows the change; a workload admin does not satisfy the guard; two concurrent demotions leave exactly one admin; bootstrap restores the pinned admin after a fixture with zero active human admins and is a no-op on the next start.

Platform matrix:

| Platform | F-020 evidence |
|---|---|
| Linux x86_64 | Native server integration tests and the acceptance demonstration; pilot target. |
| macOS ARM64 | Compile and unit tests in CI only; no native server acceptance. Native client checks remain F-065. |
| Windows x64 | Compile and unit tests in CI only; no native server acceptance. Native client checks remain F-065. |

Server logic is platform-neutral; the owner-only data directory, umask and loopback binding come from F-018. Run `python3 scripts/verify.py` before review.

## Risks

Tenant isolation is the main risk: keep every query in org-scoped repositories, never accept org/account/device/role from a body, and review each SQL predicate. A missed predicate is a cross-tenant leak even if the route table is correct. The route-table test protects route coverage, not query coverage, so add repository tests per resource.

Last-admin protection must be transactional: a read-then-write outside the writer or a count outside the transaction can leave zero admins. Bootstrap must never run for an organisation that still has an active human admin, or it becomes an admin-takeover path. A misconfigured pinned subject is a recovery hazard; log only the org ID, not the subject or issuer.

Device revocation must not be cached: check the grant and membership on every request, and ensure refresh cannot mint a token for a revoked grant. Uniform 404s must not vary by body, status or timing-sensitive extra queries; do not add an existence check that distinguishes another org.

Migration 003 deliberately drops every existing credential, so an upgrade invalidates all sessions and forces one re-login; document it as expected rather than a defect, and never copy pre-003 tokens forward. Rollback relies on backups; do not attempt an automatic downgrade. A failed migration must leave the database untouched. Do not put real identities, tokens or org data in tests or logs.

**Coordinator decisions (settled).**

- Revoking the last device of the last human admin is allowed; the membership is unaffected and the admin can sign in again, with config bootstrap as the recovery path (accepted as proposed).
- `PATCH`/`DELETE /v1/admin/members/{account_id}` and `POST /v1/admin/devices/{device_id}/revoke` are the fixed paths; F-022 binds to them.

## Documentation

Update docs/system.md § Identity and routing and § Remote transport and sign-in with the org/role/device-grant model, the three auth classes, the 404 rule, immediate revocation, exchange org resolution and bootstrap recovery; § Durable records with server schema 3, the credential recreation and forced re-login, the separate-database rule and forward-only rollback. Update docs/digitalocean.md § Deployment boundary, § Server data layout and § Proposed wire contract with config keys (`public_origin`, `[[organisations]]`), admin routes, the readiness line after migrations/bootstrap/writer and backup-before-migration. Update docs/experience.md § First launch with verified organisation/role display and § Who is running each agent with the role/kind distinction. Add the `serve` config and recovery steps to README and record evidence for docs/hld/16-development-backlog.md § F-020 in the S03 as-built entry. State explicitly that local journal schema 1 is unchanged, that local schemas 2–4 belong to F-019/F-022/F-064 (no `profiles.json`, no sidecars), that no environment-gated test hooks exist, and that macOS/Windows server acceptance is not claimed.

Approved by Claude as sprint coordinator on 2026-12-21 against the operator decisions and coordinator rulings R1–R12 in [S03 design rulings](S03-design-rulings.md).
