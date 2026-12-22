# DigitalOcean deployment design

**Target for the first self-hosted pilot.** No infrastructure has been created. The current Rust binary implements the offline terminal preview. The server, service commands and endpoints below are implementation contracts.

## One host, one owner of the data

```text
macOS / Windows / Linux
  Postquay desktop service  ─── HTTPS + WSS / 443 ───┐
                                                     │
 DigitalOcean · London LON1 · one Linux Droplet       │
 ┌───────────────────────────────────────────────────▼──┐
 │ Caddy · public TLS endpoint                          │
 │     └── loopback 127.0.0.1:8787                     │
 │          postquay serve · Rust / Tokio / Axum        │
 │           ├── SQLite · accounts, grants, events      │
 │           ├── immutable files · bodies, attachments   │
 │           └── maintenance · recovery, purge, backup   │
 └─────────────────────────┬────────────────────────────┘
                           └── encrypted off-host backups
```

Start with a Linux LTS image on one general-purpose or basic Droplet in [London LON1](https://docs.digitalocean.com/platform/regional-availability/). A pilot sizing hypothesis is 2 vCPUs, 2–4 GiB RAM and at least 50 GiB local SSD. Verify capacity and price when provisioning. Benchmark with several simultaneous 150 MiB transfers. Reserve space for temporary uploads, WAL, backup staging and operating system updates. Start alerting at 70% used, stop admitting new bulk transfers at 85% and reserve capacity for control records. Revisit after observing actual retention and growth.

The Droplet is a single point of failure. If it goes offline, each workstation keeps its durable inbox and holds authorised pending sends. No new claims or remote administration until recovery. An operator can move the server by restoring the data directory on another compatible host. A second active writer against the same database is unsafe; `postquay serve` enforces one writer by holding an exclusive lock on `server.lock` in the data directory for its lifetime and refusing a second instance with `data_dir_locked` before it opens or migrates the database. If busy writers become a measured bottleneck or failover becomes essential, move the server's record store to PostgreSQL behind the same API.

The F-018 implementation slice was `postquay serve --config /etc/postquay/server.toml`, binding loopback only by default, owning `/var/lib/postquay/server.sqlite3` with schema version 1 and exposing only `GET /livez` and `GET /readyz`. F-019 adds schema version 2 and the auth routes (`/v1/auth/config`, `/v1/auth/exchange`, `/v1/auth/refresh`, `/v1/auth/logout`) plus the authenticated `GET /v1/session`. F-020 adds schema version 3, operator-pinned organisations and bootstrap, mandatory organisation membership and device grants, tenant isolation and the admin member/device routes. F-021 adds schema version 4 and the channel routes `POST`/`GET /v1/channels`, `GET /v1/channels/{id}`, `GET /v1/channels/{id}/roster`, `GET /v1/channels/{id}/events`, `POST /v1/channels/{id}/join`, `POST`/`GET /v1/channels/{id}/invitations`, `POST /v1/join-preview` and `POST /v1/invitations/redeem`. TLS termination, cursors, archive/purge, files, delivery and the WebSocket changes feed remain later stories.

## Deployment boundary

- Create a separate engineering project. Pick a domain owned by the operator and point its DNS at the Droplet. Provide IPv6 records only if the service and firewall are configured for IPv6. Accept HTTPS and secure WebSocket traffic on TCP 443. If using HTTP validation or redirects, allow TCP 80 to Caddy. Limit SSH to operator addresses or a private administration network. Apply the [DigitalOcean Cloud Firewall](https://docs.digitalocean.com/products/networking/firewalls/) to the actual Droplet. Keep the application listener, database, diagnostics and metrics private.
- Use key-based administration and a dedicated unprivileged service user. Run the server under systemd with restart on failure, a bounded shutdown, a restrictive file creation mask and write access limited to its state directory. Keep configuration in /etc/postquay. Use service credentials or another protected secret source. Never put secrets into command-line options or public logs.
- Use Caddy for TLS and [WebSocket upgrades](https://caddyserver.com/docs/caddyfile/directives/reverse_proxy). Accept forwarded addresses only from the local proxy. Stream large file requests in bounded chunks. Disable caching of private data. Redact headers, body, query parameters, invitation codes and file names from logs. Expose a minimal liveness response and keep detailed readiness checks internal.
- Each operator signs in to Postquay through the configured OIDC provider. Bootstrap the first admin by pinning the expected issuer and subject for each organisation in the server configuration. Bootstrap only applies when an organisation has no active human administrator; it never demotes an existing admin and never grants admin to the first anonymous arrival. It is idempotent across restarts and restores the pinned admin if every human admin is disabled or removed, which is the tested operator recovery path. Pre-provision additional people with `POST /v1/admin/members` by `{issuer, subject}` before their first sign-in, or by `{account_id}` for an existing account. Protect the last active human administrator: demote, disable and remove return 409 `last_admin`. Neither the server process nor any coding workstation needs a DigitalOcean control-plane token for normal operation. On the workstation, the client keeps named profiles in the local journal (schema 3): each pins origin, organisation and device, and remote channels are created or joined through one profile. The client calls only the documented auth and channel routes; it adds no server endpoint and never opens an invitation host other than the selected profile's origin.
- Run the server with `postquay serve --config /etc/postquay/server.toml`. The `[server]` table accepts `listen` (default `127.0.0.1:8787`), an absolute required `data_dir`, `allow_non_loopback` (default `false`), `shutdown_timeout_seconds` (default `10`) and `log_level` (default `info`). The required `[auth]` table accepts `issuer` (https, or loopback http only with `allow_loopback_issuer = true` for development), `client_id`, `scopes` (default `openid profile email`), `device_code` (default `false`), `access_token_ttl_seconds` (default `900`), `refresh_token_ttl_seconds` (default `2592000`), `jwks_cache_seconds` (default `300`) and `clock_skew_seconds` (default `60`). This is a public PKCE client with no client secret. The top level accepts an optional `public_origin` (https, loopback http for development) used in invitation links and a `[[organisations]]` array of operator-pinned organisations: each entry has a UUID `id`, a `name`, a `bootstrap_admin_issuer` and a `bootstrap_admin_subject`. A bad UUID, duplicate ID, blank name or insecure `public_origin` is refused as `invalid_config` before binding or migrating. Unknown keys are refused and no secret may be given on the command line or inline; a non-loopback listener requires the explicit opt-in. The server takes an exclusive data-directory lock first, binds, applies migrations, runs bootstrap and starts the writer before printing one JSON readiness line (`schema_version: 5`) on stdout; a second instance on the same data directory exits 1 with `data_dir_locked` before binding or opening the database. Bootstrap creates each configured organisation if absent and, only when it has no active human administrator, restores the pinned `(issuer, subject)` account as an active human admin in one transaction; it never demotes an existing admin, is idempotent across restarts and is the recovery path when every human admin is disabled or removed. A startup failure, including a bootstrap failure, prints the versioned error envelope, no readiness line and exits non-zero (2 for configuration or usage, 1 for startup or runtime). Back up `server.sqlite3` before applying a migration; migration 003 drops every org-less F-019 credential, so every client signs in once again. SIGTERM or Ctrl-C drains, checkpoints the WAL and exits 0. Logs contain only method, route template, status and latency; never tokens, ID tokens, codes, verifiers, state, nonce, request bodies, headers or query strings, and bootstrap logs only the organisation ID.
- Track TLS renewal, memory, disk headroom, failed logins, queue age, SQLite write latency, WAL growth, open transfers, backup age and most recent restore test. Give on-call staff clear alarms for stale backups and a held purge.

Example Caddy site once the server exists. Replace the reserved example name with the real host.

```caddyfile
comms.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

## Server data layout

```text
/var/lib/postquay/
  server.lock                    exclusive single-writer lock (owner-only, never deleted)
  server.sqlite3                 schema 4: organisations, channels, ordered events, accounts, devices, memberships, grants, credentials, channel agents/names/memberships, invitations
  server.sqlite3-wal, -shm       SQLite WAL and shared memory (transient)
  files/<channel-id>/<blob-id>   immutable bytes
  stage/<channel-id>/<upload-id> resumable writes on the same filesystem
  maintenance/                   durable job state and checkpoints
```

F-018 creates the data directory 0700 under a umask of 0077 and `server.sqlite3` 0600. An existing data directory must already be owner-only; group or other permission bits are refused rather than changed. `server.lock` is 0600 and held exclusively for the process lifetime, so a second `serve` on the same directory exits 1 with `data_dir_locked` before opening or migrating the database. The database carries `application_id` 0x50515356 ("PQSV") and `user_version` 4. Schema 2 adds `accounts`, `devices`, `refresh_credentials`, `access_tokens` and `exchanged_id_tokens`; only SHA-256 hashes of access and refresh credentials are stored, and replay rows hash the JWS signing input rather than the encoded signature. Schema 3 adds `org_memberships`, `device_org_grants` and content-free `org_audit`, and recreates `refresh_credentials` and `access_tokens` with a mandatory `org_id` referencing `organisations`; every pre-003 credential is dropped, so clients sign in once again. Schema 4 adds channel visibility, history policy, lifecycle state and operation dedup columns plus `channel_agents`, `channel_agent_names`, `channel_memberships` and `invitations`; an invitation stores only the lowercase hex SHA-256 of its 256-bit secret, so no invite secret exists at rest, and `events` and `org_audit` carry no secret. Schema 4 drops no credential. A device has at most one active grant per organisation and re-granting reactivates the existing row. One dedicated thread owns the only write connection; reads use separate read-only connections. Every admin mutation and every channel mutation is one short `BEGIN IMMEDIATE` transaction that also appends its event and advances `head_seq`; invitation expiry is swept in the same transaction before any reserved-name check. Each migration is one transaction and forward-only; a newer schema, an unversioned nonempty database, a foreign database and an incomplete current schema are refused without modification. Back up the database before an upgrade and never copy a live database file in isolation; rollback means stopping the server, restoring the pre-migration copy and running the previous binary.

Represent every path component with a server-generated opaque ID. Forbid executable permissions on uploads. Keep the entire tree outside the web root. Authorise downloads by channel, membership, agent grant and message association. An ID alone grants no access. Encrypt stored message content and attachments with a vetted library, protect the wrapping keys separately, and test recovery with the necessary key versions. The service can read the data.

### Proposed wire contract

The F-022 client consumes only these routes; it adds no server endpoint. F-064 extends the wire contract with the session, device-alias and agent rename/assign rows below and carries attribution labels only in authorised roster, context, inbox and thread JSON; labels are redacted from logs. A signed-in profile calls `GET /v1/auth/config`, `POST /v1/auth/exchange`, `POST /v1/auth/refresh`, `POST /v1/auth/logout`, `GET /v1/session`, `GET /v1/channels`, `POST /v1/channels`, `POST /v1/join-preview` and `POST /v1/invitations/redeem`. Remote message delivery and receipts remain F-023.

| Request | Responsibility |
|---|---|
| GET /v1/auth/config | Pre-auth; return the issuer, client id, scopes and device-code availability |
| POST /v1/auth/exchange | Pre-auth; validate an ID token and replay keyed on the JWS signing input, then issue opaque access and refresh credentials and return the verified subject and issuer |
| POST /v1/auth/refresh | Pre-auth; consume and rotate a refresh secret, detect reuse and revoke the device |
| POST /v1/auth/logout | Pre-auth; revoke the device grant from the refresh secret, idempotent for a revoked secret |
| GET /v1/session | Tenant; verify the pinned organisation, device grant, membership and expiry; return account, device, org `{id, name, role, kind}` and expiry, with no secrets |
| GET /v1/org | Tenant; return only the caller's organisation ID, name, role and kind |
| GET /v1/admin/members | Tenant admin; bounded (limit ≤200) list of account ID, role, kind, state and creation time for the caller's organisation |
| POST /v1/admin/members | Tenant admin; add by `{account_id}` or by `{issuer, subject}` before first sign-in; 409 `member_exists` |
| PATCH /v1/admin/members/{account_id} | Tenant admin; change role and/or state; uniform 404 across organisations; 409 `last_admin`; disabling ends that account's open agent sessions in the organisation |
| DELETE /v1/admin/members/{account_id} | Tenant admin; mark removed; uniform 404; 409 `last_admin`; removal ends that account's open agent sessions in the organisation |
| POST /v1/admin/devices/{device_id}/revoke | Tenant admin; revoke the device's grant for the caller's organisation, idempotent 204; the next request and refresh fail 401 `device_revoked`; the same transaction ends that device's open agent sessions in the organisation |
| GET /v1/channels | Tenant; list only the caller's active memberships with channel ID, name, visibility, history policy, role, generation, lifecycle state and `visible_from_seq` |
| POST /v1/channels | Tenant; create a private or team-open channel from `{name, display_name?, visibility?, history_policy?, agent, operation_id?}`; duplicate `(org_id, name)` is 409 `channel_exists`; replay with the same `operation_id` and body is 200, a changed body is 409 `operation_conflict` |
| GET /v1/channels/{id} | Tenant; channel detail for a member, including role and `visible_from_seq`; uniform 404 for a non-member or another organisation |
| GET /v1/channels/{id}/roster | Tenant member; one row per open agent session with agent, kind, account, username, hostname, device, session, tool, server-derived status and last seen; a row whose device grant or organisation membership is inactive reads offline; uniform 404 across tenants |
| GET /v1/channels/{id}/events | Tenant member; bounded ordered page (`after_seq`, limit ≤100) from the membership's `visible_from_seq` |
| POST /v1/channels/{id}/join | Tenant; direct join of a `team_open` channel with a new agent name; 409 `channel_not_open` for private, `agent_name_taken`, `channel_full`; idempotent 200 for the same account and name |
| POST /v1/channels/{id}/invitations | Tenant channel or organisation admin; create a single-use invitation for `{intended_account_id, agent_name}`; returns the invite string once; 409 `invite_exists`/`agent_name_taken` |
| GET /v1/channels/{id}/invitations | Tenant channel or organisation admin; bounded metadata list without any secret or hash |
| POST /v1/join-preview | Tenant; preview origin, organisation, channel, offered agent, history policy and `visible_from_seq`; performs no write |
| POST /v1/invitations/redeem | Tenant; redeem a one-use invitation transactionally; same-account replay is 200, another account 410 `invite_consumed`, wrong account 403 `invite_wrong_account`, expired 410 `invite_expired` |
| POST /v1/sessions | Tenant; derive organisation, account, device and hostname from the token and committed rows, create or refresh one active session per channel/agent/device and append `session_started` |
| POST /v1/sessions/{session_id}/heartbeat | Tenant; refresh `last_seen` for the owning account and device; 409 `session_closed` for an ended, revoked or expired session |
| DELETE /v1/sessions/{session_id} | Tenant; end the owner's session and append `session_ended`; idempotent |
| PATCH /v1/devices/{device_id} | Tenant; edit the enrolled device alias for the owner or an organisation admin; labels validated and capped |
| POST /v1/channels/{id}/agents/{agent_id}/rename | Tenant organisation admin; retire the old name, add the new one, keep the agent ID; 409 `agent_name_conflict` (active name or a pending unexpired invitation reservation)/`name_retired`/`operation_conflict`; a channel admin who is not an organisation admin gets 403 `forbidden` |
| POST /v1/channels/{id}/agents/{agent_id}/assign | Tenant organisation admin; transfer the agent to an active member with an active membership and an unrevoked device that has an active organisation grant, end open sessions, reset `visible_from_seq` (1 for `full`, head + 1 for `from_join`) and append `agent_assigned`; 409 `membership_revoked` for an inactive membership, 409 `no_eligible_device` when no eligible device exists, 403 `forbidden` for a channel admin who is not an organisation admin; keeps the agent's channel role; idempotent by operation ID |
| POST /v1/channels/{id}/messages | Validate immutable files, generation, sender and operation ID before commit |
| GET /v1/events over WSS | Authenticated change hints for authorised channels, multiplexed per profile |
| GET /v1/channels/{id}/changes?after=N | Fetch an ordered, bounded page after the last durable sequence |
| POST /v1/channels/{id}/uploads | Reserve bytes and return an expiring upload ID |
| PATCH /v1/uploads/{id} | Append at a checked offset, return the durable next offset, reject overlap |
| GET /v1/operations/{id} | Reconcile an uncertain operation for its authorised submitter |
| POST /v1/messages/{id}/claims | Issue or renew a fenced work lease |
| GET /v1/channels/{id}/coordination | Read scoped assignments, revisions, membership and handover receipts |
| POST /v1/join-preview | Validate an enrolment session, target identity and invitation or team-open policy |
| POST /v1/channels/{id}/transition-preview | Preview a [membership or assignment change](coordination.md) with required consent |
| POST /v1/transitions | Submit an actor-bound preview and correlate pending or committed results |
| POST /v1/admin/channels/{id}/preview | Return current impact and a time-limited action ticket |
| POST /v1/admin/channels/{id}/{action} | Archive, restore or start a purge under a freshly authenticated human grant |

Every route is classified `Public` (health), `PreAuth` (the auth endpoints) or `Tenant` (everything else); a `Tenant` route is wrapped with the `AuthContext` extractor, so it cannot run without a valid access token and a mandatory pinned organisation, and there is no optional tenant context. Every repository query includes `org_id = ?`; another organisation's ID returns the same 404 `not_found` body as a random ID. A revoked device grant takes effect on the next request. Use authenticated headers, including the WebSocket opening handshake. Keep credentials out of URLs. A stream indicates that a channel changed. The durable changes feed carries the actual messages. Drop subscriptions when membership lapses. On reconnect check permissions and generation before sending any queued operation. A dropped notification cannot lose a committed message.

## Backup and restore runbook

1. Define recovery objectives with the operator. Pilot targets are at most 24 hours of lost history and restoration within four hours. These are unverified targets. Back up at least daily and before migrations. Keep encrypted copies outside this Droplet in a separately controlled destination with an agreed retention period. Confirm geography and retention for every copy.
2. Hold a maintenance lease that blocks physical file reclamation. Take a consistent [SQLite online backup](https://www.sqlite.org/backup.html), enumerate referenced immutable blobs from that snapshot, copy them and verify digests and counts. Include the schema version, application build, policy revision and backup timestamp. Exclude staged uploads and ephemeral login sessions. Release the lease on completion or a recorded failure. Do not copy a live database file in isolation. The server schema is forward-only: to roll back an upgrade, stop the server, restore the pre-migration copy, then run the previous binary; an older binary refuses a newer schema.
3. Preserve and verify deletion records independently of routine snapshots. Keep recovery keys outside the Droplet with documented custodians. A purge must account for in-progress backup jobs, retained generations and backup expiration. [DigitalOcean automated Droplet backups exclude attached volumes](https://docs.digitalocean.com/products/backups/details/limits/). Include them explicitly if storage moves off the boot disk.
4. Restore onto a clean isolated host. Verify the backup manifest, SQLite integrity and referenced file hashes. Apply the latest deletion and revocation records, invalidate sessions and leases, and expire interrupted uploads before opening access. Refuse to serve if current revocation history cannot be verified. Reconcile any messages accepted after the restored watermark with surviving device journals.
5. Fence the old instance before moving traffic. Test a synthetic sign-in, attachment transfer, claim, reply, archive and restore from a second machine. Then move DNS or the reserved IP. Record measured recovery time and data gap. Repeat the exercise before live cutover and after backup format changes.

## Pilot acceptance

Use synthetic messages. Require successful tests of a dropped connection after commit, disconnect during upload, full disk guard, proxy restart, expired login, simultaneous claims, lost Droplet restore and purge with an offline laptop. Verify the client continues serving unaffected local channels while the remote is unreachable. Do not migrate existing Comms data until the [cutover plan](delivery.md) passes.

F-021's sprint exit (S03 R11) is exercised against the real server with two synthetic organisations and an in-process OIDC issuer: an administrator creates a private channel, invites a second organisation member by intended account and reserved agent name, the invitee previews and redeems once, the same account replays the redemption idempotently, a different account is refused without consuming the invite, and the member then reads the channel, roster and only its `from_join` events. The same suite proves team-open direct joins and idempotent repeats, duplicate channel/name/agent races with exactly one winner, expired-invitation sweeps that free the reserved name, retired names staying reserved across a restart, uniform cross-tenant 404s for channel, roster, invitations and events, event contiguity with `head_seq = MAX(seq)`, and that the invite secret never appears in logs, the database, the WAL or events. The expired-invite path runs in-process with an injected clock because there is no environment-gated test clock (R1). macOS ARM64 and Windows x64 server acceptance is not claimed; native client evidence is F-065.
