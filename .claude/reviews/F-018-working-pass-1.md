# F-018 working review, pass 1

Reviewed the working tree over 438f0e3 on `sprint/s03` (no commits; all changes are unstaged or untracked). Diff and new files: `Cargo.toml`, `Cargo.lock`, `README.md`, `docs/digitalocean.md`, `docs/system.md`, `src/cli.rs`, `src/domain.rs`, `src/main.rs`, `src/server/mod.rs`, `src/server/config.rs`, `src/server/fs.rs`, `src/server/migrate.rs`, `src/server/db.rs`, `src/server/events.rs`, `src/server/http.rs`, `src/server/shutdown.rs`, `src/server/schema/001_init.sql`, `tests/cli.rs`, `tests/server.rs`.

## Scope

F-018 acceptance: run a temporary server, race two appends, verify contiguous sequence numbers and recover after termination. Traced every plan clause: `serve --config PATH`, TOML validation and loopback opt-in, separate SQLite database and schema 001, forward-only migrations and refusal of newer/unversioned/foreign databases, one writer thread and bounded queue, read-only connections, append transaction and contiguity/immutability triggers, `ROUTES` with Public/PreAuth/Tenant classes, `livez`/`readyz`, 64 KiB body cap and 10 s timeout, readiness ordering, SIGTERM/Ctrl-C shutdown, logging redaction, exit codes and error envelope, crash recovery, platform matrix and documentation.

Exclusions confirmed: no OIDC, accounts, devices, credentials, organisations bootstrap, memberships, tenant checks, channel/invitation API, profiles, attribution capture, WebSocket, publish, files, backups, retention, purge, TLS/Caddy, systemd unit, deployment or PostgreSQL. Only `GET /livez` and `GET /readyz` are exposed; no unauthenticated data endpoint exists.

## Issues found and fixed

- High, `src/server/mod.rs` and `src/server/db.rs`. The first version enabled WAL before migration, so a newer, unversioned or foreign database was modified before being refused. Split the path into `open_plain` (connection-local pragmas only), `migrate::run`, then `enable_wal` and `secure_database` only after acceptance. `tests/server.rs` now asserts the refused database remains in `delete` journal mode and receives no readiness line.
- High, `src/server/mod.rs`. The shutdown budget was captured before waiting for the signal, so after any uptime the writer shutdown received a zero remaining timeout and a clean SIGTERM could exit 1. Capture the deadline when the signal arrives and bound the writer shutdown by the remaining budget. Added `serve_sigterm_after_uptime_exits_cleanly` with a 2 second uptime and a 1 second shutdown timeout.
- Medium, `src/server/mod.rs`. The readiness line used `println!`, which panics on a closed stdout. Replaced with `writeln!` plus an explicit flush error mapped to `writer_start_failed`.
- Medium, `src/server/db.rs`. The writer completion receiver was `std::sync::mpsc::Receiver`, making `Arc<Writer>` non-`Send`; wrapped it in `Mutex` so the concurrent-append test can share the handle.
- Medium, `src/server/fs.rs`. The initial policy refused existing data directories with wider mode bits. The plan requires refusing symlinks/reparse points and non-owner directories, and creating new directories 0700; an existing operator directory is now accepted when it is a real directory owned by the current user. New directories are still created 0700 under umask 0077 and the database is forced to 0600 (Unix).
- Medium, `src/server/events.rs`. The first head-conflict test used a stale expected head, but the contiguity trigger rejected the insert before the conditional update. Replaced it with a test-only temporary trigger that advances the head after the insert, exercising the zero-row conditional update and rollback; added a bounded-retry test for a persistent conflict.
- Low, `src/server/migrate.rs`. The failed-migration test now also asserts `application_id` is unchanged, proving the header pragmas roll back with the schema objects.
- Low, `src/server/shutdown.rs`. `Signal::Terminate` is constructed only on Unix; added a non-Unix dead-code allowance so the Windows cross-target Clippy check passes.
- Low, `src/server/http.rs` and tests. Fixed Clippy findings (`needless_bool`, `large_enum_variant`, `collapsible_if`), removed the invalid `Copy` derive from `RouteSpec` (the HTTP `Method` is not `Copy`), and made the log-capture test use a process-global test subscriber after the thread-local subscriber proved order-dependent under parallel tests.
- Low, `tests/server.rs`. Corrected the re-exec filter to `server::events::tests::crash_child_appender`, and added integration coverage for `bind_failed`, `insecure_data_dir`, refusal without database modification, and a long-uptime clean SIGTERM.

## Acceptance trace

- Temporary server and readiness: `serve_reports_readiness_and_health` reads the first stdout line as the single readiness JSON, polls `readyz`, checks `livez`, confirms `/v1/session` is 404, and asserts a clean SIGTERM exit on Unix.
- Race two appends: `db::tests::concurrent_appends_are_serialised_without_gaps` sends 8 × 25 appends through the bounded writer channel and asserts 200 events, sequences `1..=200`, `head_seq = 200`, and 200 unique event IDs.
- Contiguous sequence numbers: `migrate::tests::schema_enforces_contiguity_and_immutability` refuses a gap, a head that is not `MAX(seq)`, event updates and deletes; `events::tests::appends_sequential_events_and_advances_the_head` checks `1, 2` and `head = 2`.
- Recover after termination: `events::tests::recovers_contiguous_events_after_a_killed_appender` re-execs the test binary, appends 40 events with progress, SIGKILLs the child, reopens, asserts contiguous `1..n`, `head = n`, `integrity_check = ok`, and appends `n+1`. `serve_recovers_after_abrupt_termination` kills and restarts the real binary against the same data directory.
- Bad configuration and refusals: `serve_rejects_invalid_configuration` covers `missing_config`, `config_unreadable`, `invalid_config` (malformed, unknown inline secret, relative data_dir), `non_loopback_listener` and `invalid_listen_address`; `serve_refuses_unversioned_newer_and_foreign_databases` covers `unversioned_nonempty`, `unsupported_schema` and `foreign_database`; `serve_refuses_an_insecure_data_directory` and `serve_reports_a_bind_failure` cover the remaining startup codes.
- Body cap and redaction: `serve_enforces_the_request_body_limit` gets 413 for a 70 000 byte request and confirms the server is still alive; `request_logs_omit_queries_bodies_and_headers` and `serve_logs_do_not_include_request_content` assert query strings, authorization headers and bodies never appear in logs.
- Readiness and shutdown state: unit tests cover Starting → Ready → ShuttingDown, writer-down 503, and the `starting`/`ready`/`shutting_down` bodies; the SIGTERM tests cover the clean exit.
- Route table: `route_table_exposes_only_public_health_routes` asserts only `/livez` and `/readyz` exist, both GET and Public; `no_unauthenticated_data_route_exists` confirms `/v1/session`, `/v1/channels` and `/v1/events` are 404.

## Evidence

Commands run in `/data/projects/postquay`:

- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `cargo test --locked server` — 55 passed, 0 failed.
- `cargo test --locked --test server` — 10 passed, 0 failed.
- `cargo test --locked` — 224 passed, 0 failed (148 unit, 10 cli, 10 lifecycle, 10 server, 26 service, 13 session, 7 tui).
- `.venv/bin/python scripts/verify.py` — exit 0 (ledger check, skill sync, Python tests, fmt, Clippy, build, tests, diff check). The environment's default `python3` lacks Textual 7.5.0; the checked-in `.venv` supplies it.
- `cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — fails before type checking because `x86_64-w64-mingw32-gcc` is not installed (bundled SQLite C build).
- `cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — fails before type checking because the macOS C cross-compiler is not installed.
- `LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — exit 0.
- `LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — exit 0. These are static Rust checks only; neither target is linked or run.

## Platform limits

- Native evidence is Linux only: temporary server, readiness, health, 413, SIGTERM, SIGKILL restart, bad/foreign configurations, log redaction, concurrent appends and crash recovery.
- macOS ARM64 and Windows x64 are type-checked with Clippy using `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`; native server acceptance remains F-065. The Windows path uses `Child::kill()` for the abrupt-restart check; SIGTERM integration tests are Unix-only.
- No TLS, Caddy, authentication, tenant isolation, data route, backup or live channel was exercised or claimed. All data is synthetic and disposable.
- `open_reader` (the read-only per-request connection path) is exercised by unit tests only; F-018 exposes no read route, so `spawn_blocking` reads are not exercised through HTTP yet.
- Existing data directories with wider modes are accepted when owned and not a symlink; this is documented. The database file itself is 0600 on Unix.
- No file lock prevents two `serve` processes from opening the same data directory; the plan's operational rule remains "never run two writers against one DB".
- The as-built fragment `docs/sprints/as-built/S03/F-018.md` was not written because that path is reserved for the coordinator/completion step.

Verdict: clean
