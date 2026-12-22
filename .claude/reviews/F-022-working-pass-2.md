# F-022 working review, pass 2 (coordinator)

Reviewer: Claude (coordinator). Reviewed: uncommitted working tree on sprint/s03 over 6e95014, including DeepSeek pass 1 and the new files src/schema_003.sql and tests/profiles.rs.

## Scope

Acceptance entry for F-022, the approved plan .claude/plans/F-022-design.md, rulings S03-design-rulings.md, and the full diff.

## Findings

### High: remote network I/O runs on the single daemon service thread

- src/service.rs and src/profiles.rs contain no per-profile worker threads (no `thread::spawn`).
- `run_foreground` calls `reconcile_profiles(&remote)` before `print_ready`. An unreachable or slow origin therefore delays daemon readiness by up to `HTTP_TIMEOUT` (30 s) per profile, longer with the `with_token` retry.
- `handle_connection` performs blocking ureq calls inline on the accept loop. The IPC client timeout (`ipc::IO_TIMEOUT`) is 2 s, so while any remote call is in flight, local `status`, local agent send and the TUI time out, and a remote call slower than 2 s fails its own command.
- This contradicts the plan ("One std thread per signed-in profile owns network I/O … never blocks startup") and the acceptance text ("Join a remote project while a local project runs. A failed login pauses only its own profile.").

Required:
1. One std worker thread per signed-in profile owns that profile's network I/O. Workers never open the journal; they report results back to the service thread over a channel, and the service thread remains the only journal writer.
2. Remote IPC requests must not hold the accept loop: the service answers local requests while a remote create/join is in flight (either reply asynchronously when the worker result arrives, or return an accepted/provisioning state the client polls; keep within the 2 s IPC budget).
3. Reconcile runs after readiness, on the workers.
4. A worker panic or auth failure pauses only that profile and is reported in status; other profiles and local projects continue.

Required tests:
- A black-hole origin (TCP listener that accepts and never replies): daemon reports ready within 3 s.
- While a remote create or join against the black-hole origin is in flight, local `status` and a local agent send complete within 2 s.
- A retryable `service_unavailable` keeps the provisioning row and its operation_id for a later retry.
- A worker panic unit test with an injected RemoteApi: only that profile is paused.

### Low: wrong evidence in pass 1

Pass 1 reports lifecycle 2 and journal_schema 1 tests; the actual counts are 10 and 2. Report exact counts from command output.

## Sound

Schema-3 migration and its indexes, operation_id persisted before the send, invitation code read masked or from `--stdin` (never argv), remote inbox/thread/send/reply returning `unsupported` until F-023.

## Evidence

`cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked` and `python3 scripts/verify.py` pass on the reviewed tree. The finding is structural (code inspection of service.rs, profiles.rs, ipc.rs, client/http.rs).

Verdict: changes requested
