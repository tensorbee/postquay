# F-018, Rust server and SQLite event log

## Scope

S03 private self-hosted server. Depends on F-009. Adds `postquay serve --config PATH`, the separate server database and the ordered event store. Does not claim the story or edit ledgers.

Follow [docs/digitalocean.md](../docs/digitalocean.md) § One host, one owner of the data, § Deployment boundary, § Server data layout, § Proposed wire contract and § Backup and restore runbook; [docs/system.md](../docs/system.md) § One service on each machine, § Durable records and § Publish and replay; [docs/agents.md](../docs/agents.md) § Operator workflow. Apply `.claude/skills/storage-lifecycle.md`, `message-integrity.md`, `risk-routing.md`, `lld-discipline.md` and `voice-rules.md`.

Affected paths:

- new `src/server/{mod,config,migrate,db,events,http,shutdown,fs}.rs` with unit tests inside them
- new `src/server/schema/001_init.sql`
- `src/cli.rs` (`serve` route, help, exit codes), `src/main.rs` (`mod server`)
- `Cargo.toml`/`Cargo.lock` (Axum 0.8, Tokio, tower-http, rusqlite, serde, toml, tracing)
- `tests/server.rs`, `tests/cli.rs`

The local journal (`src/journal.rs`, `src/schema.sql`, schema 1) is unchanged; F-019 owns local schema 2 and F-022 local schema 3.

Exclusions: no OIDC, accounts, devices or credentials (F-019); no organisation bootstrap, memberships, roles, device grants or admin routes (F-020); no channel or invitation API (F-021); no profiles, CLI/TUI registry or local migrations (F-019/F-022); no attribution capture (F-064); no WebSocket, message publish, files, backups, retention, purge, TLS/Caddy, systemd unit, deployment or PostgreSQL. F-018 exposes only `GET /livez` and `GET /readyz`; no unauthenticated data endpoint exists.

## Design

**Configuration.** `serve --config PATH` requires a readable TOML file parsed with `#[serde(deny_unknown_fields)]`:

- `[server] listen = "127.0.0.1:8787"` (default), `data_dir` (required, absolute), `allow_non_loopback = false`, `shutdown_timeout_seconds = 10`, `log_level = "info"`.
- A non-loopback listener is refused unless `allow_non_loopback = true`; `:0` is allowed so tests bind an ephemeral port.
- No secret is accepted on the command line or inline in config; secret material is referenced by file path.

**Process model.** `serve` runs a Tokio multi-thread runtime. One dedicated `std::thread` owns the write `rusqlite::Connection`; requests arrive on a bounded `std::sync::mpsc::sync_channel` (capacity 64) and reply through `tokio::sync::oneshot`; `try_send` full → 503 `queue_full` retryable. Each write is one short `BEGIN IMMEDIATE` transaction with no network, file or logging I/O inside. Reads open a separate read-only connection per request (`PRAGMA query_only=ON`, WAL, `busy_timeout`, foreign keys) inside `tokio::task::spawn_blocking`. A `Clock` trait is injected into server state for tests; there is no environment-gated test hook or test clock in the production binary.

**SQLite settings.** Writer and readers set `journal_mode=WAL`, `foreign_keys=ON`, `busy_timeout=5000`; the writer sets `synchronous=FULL` for control records. The data dir is created 0700 under a restrictive umask (0077); the database is 0600; symlink/reparse and non-owner-owned data dirs are refused. The server database is separate from the local journal and carries `PRAGMA application_id = 0x50515356` ("PQSV").

**Schema 001.** `src/server/schema/001_init.sql` runs in one transaction and sets `user_version = 1`:

- `organisations(org_id TEXT PRIMARY KEY CHECK(length(org_id)=36), name TEXT NOT NULL, created_at TEXT NOT NULL) STRICT` — created empty here; F-020 owns config bootstrap, memberships and admin routes.
- `channels(channel_id TEXT PRIMARY KEY CHECK(length(channel_id)=36), org_id TEXT NOT NULL REFERENCES organisations(org_id), head_seq INTEGER NOT NULL DEFAULT 0 CHECK(head_seq>=0), generation INTEGER NOT NULL DEFAULT 1, created_at TEXT NOT NULL) STRICT`.
- `events(channel_id TEXT NOT NULL REFERENCES channels(channel_id), seq INTEGER NOT NULL CHECK(seq>=1), event_id TEXT NOT NULL CHECK(length(event_id)=36), kind TEXT NOT NULL, payload TEXT NOT NULL DEFAULT '{}', created_at TEXT NOT NULL, actor_account_id TEXT, actor_device_id TEXT, actor_agent_id TEXT, actor_session_id TEXT, actor_username TEXT, actor_hostname TEXT, actor_agent_name TEXT, PRIMARY KEY(channel_id,seq), UNIQUE(channel_id,event_id)) STRICT`; a NULL attribution column means a system event.
- Index `events_by_kind(channel_id, kind)`.

Triggers: `events_contiguous` (`BEFORE INSERT`, `NEW.seq = (SELECT head_seq FROM channels WHERE channel_id=NEW.channel_id)+1`); `events_immutable_update` and `events_immutable_delete` (abort); `channels_head_matches_max` (`BEFORE UPDATE OF head_seq`, `NEW.head_seq = OLD.head_seq+1` and `NEW.head_seq = (SELECT COALESCE(MAX(seq),0) FROM events WHERE channel_id=NEW.channel_id)`).

**Migrations.** `migrate.rs` reads `PRAGMA user_version`: 0 on an empty DB applies 001 in one transaction and sets `user_version=1` plus `application_id`; 0 on a nonempty DB → `UnversionedNonEmpty`; version above the latest → `UnsupportedSchema`; version 1 with a wrong `application_id` or missing tables/triggers → `ForeignDatabase`/`InvalidSchema`. Pending migrations apply in order, each in its own transaction. Migrations are forward-only; an older binary refuses a newer schema.

**Event append.** `events::append(channel_id, kind, payload, Option<AttributionSnapshot>)` reads `channels.head_seq`, inserts `seq=head+1` writing all seven actor columns (NULL for system events), then `UPDATE channels SET head_seq=? WHERE channel_id=? AND head_seq=?`; zero rows affected → rollback and retryable `head_conflict`. The triggers refuse a gap and a head that is not `max(seq)`. Event IDs are server-generated UUIDs; events are immutable. F-064 supplies the verified snapshot at authenticated append; F-018 never accepts caller identity fields. Tests insert an organisation and channel fixture directly; F-021 creates channels over HTTP.

**HTTP surface.** The router is built from one `ROUTES` table of `{method, path_template, auth_class, handler}`. Classes `Public`, `PreAuth` and `Tenant` are defined from the start; F-018 populates only Public `GET /livez` and `GET /readyz`. F-019 adds PreAuth auth routes and the Tenant `/v1/session`; F-020/F-021/F-064 add Tenant data routes. `livez` returns 200 `{"status":"ok"}` while alive; `readyz` returns 200 `{"status":"ready"}` only when migrations and the writer are up, otherwise 503 `{"status":"starting"}` or `{"status":"shutting_down"}`. Bodies stay minimal per [docs/digitalocean.md](../docs/digitalocean.md) § Deployment boundary. `tower-http` `RequestBodyLimitLayer` (64 KiB) and `TimeoutLayer` (10 s) apply to every route.

**Startup, readiness and shutdown.** Bind the listener first to learn the bound address (`:0`), apply migrations, start the writer, then print exactly one JSON readiness line on stdout: `{"ready":true,"listen":"127.0.0.1:PORT","schema_version":1}`. F-020 inserts config bootstrap between migrations and this line. Any startup failure prints the structured error envelope instead, prints no readiness line and exits non-zero. SIGTERM (Unix) and Ctrl-C stop accepting, set `shutting_down` (readyz 503), send `Shutdown` to the writer, drain within `shutdown_timeout_seconds`, checkpoint WAL, close and exit 0; timeout → log and exit 1. SIGKILL leaves WAL for SQLite recovery.

**Logging and limits.** `tracing`/`tracing-subscriber` to stderr; one line per request with method, matched route template (`MatchedPath`), status and latency only. Never log headers, bodies, query strings, tokens, invitation codes or file names. Startup errors are a structured JSON envelope on stdout (no readiness line); runtime logs never include request content. Exit codes: 0 clean shutdown, 2 invalid config/usage, 1 runtime/startup failure.

**Error codes.** `missing_config`, `config_unreadable`, `invalid_config`, `invalid_listen_address`, `non_loopback_listener`, `insecure_data_dir`, `foreign_database`, `unversioned_nonempty`, `unsupported_schema`, `invalid_schema`, `migration_failed`, `bind_failed`, `writer_start_failed`, `queue_full`, `head_conflict`, `unknown_channel`, `shutdown_timeout`, `internal_error`. HTTP errors use `{"error":{"code","retryable","description"}}` with 400/409/503/500 as appropriate; descriptions never echo payloads.

**Failure behaviour and recovery.** Migration failure rolls back the current transaction, leaves `user_version` unchanged, keeps readyz 503 and exits non-zero. A newer schema is refused without touching the DB. Writer panic or queue exhaustion makes readyz 503; in-flight transactions either commit or roll back. After SIGKILL, reopen runs SQLite WAL recovery; the contiguity trigger and `head_seq=max(seq)` check detect any gap. Rollback: stop the server, restore the pre-migration database copy taken by the operator, then run the previous binary; migrations are forward-only and an older binary refuses a newer schema.

**Acceptance demonstration.**

1. Temporary server: `tests/server.rs` spawns `postquay serve --config` with a temp data dir and `listen="127.0.0.1:0"`, reads the readiness line and polls `/livez` and `/readyz`.
2. Race two appends: an in-process unit test under `src/server/` sends concurrent `AppendEvent` requests through the writer channel.
3. Contiguous sequence numbers: assert exactly N events, sequences `1..N`, `count(*)=max(seq)`, `channels.head_seq=max(seq)`, and a direct gap insert is refused by `events_contiguous`.
4. Recover after termination: a unit test under `src/server/` re-execs `current_exe()` as a child appender (`--exact`, plus test-only env vars for DB/channel/count read only by `#[cfg(test)]` code), SIGKILLs it after progress, reopens and asserts contiguity and `head_seq=max(seq)`. `tests/server.rs` keeps the real-binary SIGTERM clean exit and SIGKILL-then-restart readiness checks.
5. Also verify bad config, non-loopback refusal, newer/unversioned DB refusal, 413 body cap and log redaction.

**Platform matrix.** Linux is the pilot target and runs native `serve`, readiness, SIGTERM/SIGKILL, migration, race and crash tests. macOS and Windows must compile and pass unit tests in CI; signal integration tests are Unix-only, Windows uses `Child::kill()` for abrupt restart and a portable readiness test. Native macOS/Windows server acceptance remains in F-065 unless the operator decides otherwise.

**Coordinator decisions (settled).**

- None open.

## Tests

Unit tests in `src/server/`:

- config parse/refusal; migration on a blank DB, reopen twice, refuse newer/unversioned/foreign DB, force a failing migration and assert no partial objects and `user_version` unchanged
- append transaction rollback on trigger failure; `head_conflict` retry; reader sees committed events after writer commit
- two appenders race without gaps; the crash child appender re-exec test; readiness state transitions; log formatter omits query/body/headers; shutdown state
- route table exposes only Public health routes and marks every future data route for the Tenant extractor.

Integration `tests/server.rs`: real binary, readiness line ordering, livez/readyz, body cap, SIGTERM clean exit, SIGKILL restart, bad config exit codes. Run `cargo test --locked server`, `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, then `python3 scripts/verify.py`. Record Linux native evidence; macOS/Windows compile/unit only.

## Risks

- The server DB is separate from the local journal; a wrong `application_id` or user_version must fail closed rather than migrate.
- Never run two writers against one DB. One dedicated thread owns the write connection.
- A migration failure must not leave partial objects; each migration is one transaction.
- A crash may leave WAL/SHM files; reopen recovers, but operators must not copy a live DB in isolation.
- `channels.org_id` is NOT NULL from 001, so every fixture and test must create an organisation first; F-018 does not bootstrap one.
- The readiness line must not be printed before migrations and the writer are up; F-020's bootstrap must complete before it too, or a client can observe a half-started server.
- Logs must never include query strings or bodies; route templates only.
- The listener is loopback-only by default; non-loopback is an explicit operator decision.
- Rollback across schema versions requires a database copy because migrations are forward-only.
- No TLS, Caddy, backup, auth or tenant isolation is claimed here; those remain F-019 onward.

## Documentation

Update [docs/digitalocean.md](../docs/digitalocean.md) § One host, one owner of the data, § Deployment boundary and § Server data layout with the `serve` command, config keys, data dir permissions, schema version, readiness ordering and startup-failure envelope. Update [docs/system.md](../docs/system.md) § Durable records with the server schema (organisations, channels, events and the seven nullable attribution columns), the writer/reader split and migration/rollback rules. Update `README.md` with `postquay serve --config`, test commands, platform limits and the no-TLS/no-auth boundary. Record the acceptance evidence against [docs/hld/16-development-backlog.md](../docs/hld/16-development-backlog.md) § F-018 in `docs/sprints/as-built/S03/F-018.md`; keep the as-built entry honest about Linux-only native evidence, the unit-test crash child and deferred macOS/Windows checks.

Approved by Claude as sprint coordinator on 2026-12-21 against the operator decisions and coordinator rulings R1–R12 in [S03 design rulings](S03-design-rulings.md).
