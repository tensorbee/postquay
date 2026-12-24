# F-034 working review, pass 1 (DeepSeek microscope)

Reviewed: the working tree on `sprint/s06` over `70bc83f`, including five new source/test files. The tracked diff over `70bc83f` is 30 files (+1793/−55); the new files are `src/server/schema/009_coordination.sql` (76 lines), `src/server/coordination.rs` (3116), `src/server/routes/coordination.rs` (429), `tests/server_coordination.rs` (951) and `tests/coordination.rs` (500). `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already modified by other sprint work and are outside this story; this pass did not edit them, any ledger, `AS_BUILT.md`, `docs/sprints/as-built/` or `.claude/plans/`. `docs/sprints/as-built/S06/F-034.md` was not written (the integrator owns it).

Scope: every F-034 acceptance clause, S6-R1 (server 009, no local migration), S6-R3 (role lease `agent_sessions.last_seen + 300 s`), S6-R6 (`self_request`/`grant_required`/policy route), S6-R7 (no write on an empty delivery set), plus stale state, concurrent writes, failed operations, crash recovery, redaction, no-admin-access and unsupported platforms across the full diff.

## Findings fixed in this pass

1. **High: the session grant did not allow the new actions, so every remote coordination command failed `action_not_allowed` before reaching the coordination path.** `src/session.rs` `ACTIONS` now includes `coordination`, `transition`, `coordination_grant` and `coordination_policy`; the local fail-closed test and the real-daemon acceptance test both pass.
2. **High: the service overwrote the server's `channel_id` with the local channel ID in the coordination read response.** The deferred `Coordination` arm inserted the local ID under `channel_id`, so the daemon test saw a local UUID where the remote channel ID was expected. `src/service.rs` now inserts it as `local_channel_id` and leaves the server's `channel_id` intact.
3. **Medium: the policy route parser accepted any integer for `self_request`.** `src/server/routes/coordination.rs::parse_policy` now refuses anything other than `0|1` with 400 `invalid_payload`, matching the column CHECK and the CLI.
4. **Medium: the server schema version assertions and the backup migration fixture still expected schema 8.** `tests/auth.rs`, `tests/server.rs`, `tests/support/server.rs`, `tests/backup.rs` (restored report and `user_version`) now expect 9, and the backup fixture drops `notice_receipts`, `coordinator_leases` and `channel_coordinators` before rewriting a set as schema 6.
5. **Low: strict Clippy failures.** `tests/server_coordination.rs::release_role` needed `#[allow(clippy::too_many_arguments)]`, `src/server/coordination.rs::session_status_for` used a tuple type alias, `src/workers.rs` transition/grant helpers needed the same allow, and `tests/coordination.rs` moved `std::io::Write` into the Linux-only acceptance module so Windows and macOS cross Clippy are clean.

## Acceptance trace through the full diff

- **Server schema 009 and no local migration (S6-R1).** `src/server/schema/009_coordination.sql` adds `channel_coordinators` (one nullable holder per channel, independent `revision >= 0`, `self_request` 0|1, update attribution), `coordinator_leases` (session-bound, monotonic per-channel fencing, partial unique active lease, `active|ended|superseded`) and `notice_receipts` (event, recipient, revision, notice kind, delivered/acknowledged timestamps, FK to `events(channel_id, event_id)`). `SCHEMA_VERSION` is 9; `src/server/migrate.rs` validates the version-9 tables/indexes, upgrades a real schema-8 database, backfills one vacant row per channel with revision 0 and `self_request = 1`, leaves leases and receipts empty, refuses an incomplete current schema, and proves a failed migration leaves 8. The journal stays at local schema 10 from F-033; server 010 belongs to F-035 and server 011 stays unused.
- **Role revision independent of generation.** Every committed request, release and grant increments `revision` by one; a policy change never does. `src/server/coordination.rs` unit tests cover monotonicity, independence from `channels.generation`, vacancy, `coordinator_held`, grant authority, `self_request`/`grant_required`, policy audit with unchanged revision and failed-transaction rollback.
- **Role lease (S6-R3).** `expires_at = agent_sessions.last_seen + 300 s`; `sessions::heartbeat` extends the live lease in the same writer transaction and `sessions::end_session` ends it. `tenancy` device/account session ending and `agents` reassignment end leases too. A read derives the lease as null past `expires_at`; the next grant ends an expired lease before creating a new one. `POST .../coordination/lease` returns the same lease for the same session and 409 `coordinator_lease_conflict` for another session or device of the same agent. A release must present `lease_id` and `fencing`.
- **Vacant request and policy (S6-R6).** With `self_request = 1` a vacant request commits immediately and races are settled by the revision check; with 0 it is 403 `grant_required` before any write, and only an admin `grant` fills the role. `POST .../coordination/policy` is admin-only, audited in `mutation_receipts` (kind `policy`) and never increments the revision. `tests/server_coordination.rs` proves the policy change, the audit receipt and the refused member request.
- **One committed change and per-recipient receipts.** Each committed change appends one `coordinator_changed` event with `{revision, from_agent_id, to_agent_id}` and inserts one receipt per active member (`stand_down`, `activation` or `change`) in the same transaction; one content-free hint follows a successful non-replay mutation. Replay stores the nested `lease` object to match `RequestOutcome`.
- **Delivery marking (S6-R7).** The events handler reads the page, checks on its read connection for the caller's undelivered receipt at or below `next_after_seq`, and only then submits the short writer transaction. A page with no such receipt writes nothing; `tests/server_messages.rs::an_events_page_marks_only_the_callers_notices_delivered` covers it, and unit tests cover the page boundary and the empty set.
- **Acknowledgement and the delayed-ack rule.** `POST .../coordination/acknowledge` finds the caller's receipt for the event and revision, sets `acknowledged_at` and never touches `channel_coordinators`. Another agent's receipt is 403 `forbidden`; an unknown event or revision is the uniform 404. A revision-1 `stand_down` acknowledgement after revision 3 succeeds and the revision-3 holder is untouched (the sprint exit).
- **No admin access.** Request, release, lease and acknowledge never check the channel `admin` role; `grant` and `policy` are admin-only because they decide who may act. The acceptance test proves the coordinator still gets 403 on an invitation, an admin member change, rename, assign and another requester's resolution.
- **Routes and errors.** Seven routes (`GET .../coordination`; `POST .../coordination/{request|release|grant|policy|lease|acknowledge}`) are registered (51 total) with the new error codes `grant_required` (403), `coordinator_held` (409, with holder and revision), `stale_revision` (409), `coordinator_lease_conflict` (409) and `not_coordinator` (403); `LeaseSuperseded`, `LeaseExpired`, `Forbidden` and `NotFound` are reused. Refusal paths write nothing; a release past expiry returns `LeaseExpired` without persisting lazy expiry.
- **Bounded read.** The view is capped at 48 KiB and carries IDs, integers and state words only; the uncertain-effects list carries `effect_id`, `work_id` and `phase` and never `effect_ref`. The client response cap stays 64 KiB.
- **Client and CLI.** `src/client/http.rs` implements `coordination_read` and `coordination_action`; `src/workers.rs` reads the current revision (and lease or receipt) before each transition and submits a fresh operation ID, so a stale command is refused rather than overwriting a newer holder. `agent coordination --json`, `agent transition request|release|acknowledge --json`, `agent coordination grant AGENT_ID --json` and `agent coordination policy --self-request on|off --json` are parsed in `src/cli.rs`, dispatched through `src/service.rs` under the deferred budget, and mapped to exit codes 5 (`grant_required`, `not_coordinator`) and 6 (`coordinator_held`, `stale_revision`, `coordinator_lease_conflict`). A local channel returns exit 2 `unsupported` and writes nothing.
- **Privacy and portability.** Event payloads, receipts, the uncertain-effects list and logs carry IDs, integers and state words only; no `effect_ref`, notice text, body, name or token is logged. The notice text is rendered client-side. The code uses portable std APIs; the Linux-only acceptance helpers are `cfg`-gated. No environment-gated test hook was added to the production binary (R1).

## Retests and evidence

Focused story tests:
- `cargo test --locked --bin postquay server::coordination` — 15 passed, 0 failed.
- `cargo test --locked --bin postquay server::migrate` — 35 passed, 0 failed.
- `cargo test --locked --bin postquay server::routes::coordination` — 1 passed, 0 failed (parser rejection of identity and unknown fields, and `self_request` range).
- `cargo test --locked --test server_coordination` — 3 passed, 0 failed (race/release/grant/delayed-ack/policy/no-admin-access; non-member/unknown errors; replay/conflict).
- `cargo test --locked --test coordination` — 2 passed, 0 failed (local fail-closed on every platform plus the disposable-Secret-Service read/transition/policy flow through the worker).
- `cargo test --locked --test server_messages an_events_page_marks_only_the_callers_notices_delivered` — 1 passed, 0 failed.

Regression and integration:
- `cargo test --locked` — 962 test runs, 0 failed across 38 test binaries.
- `python3 scripts/verify.py` — exit 0; sprint and skills checks, Python tests, fmt, native Clippy, build, all Rust tests and `git diff --check` passed.

Static and full gate:
- `cargo fmt --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — clean.

Before the session-action fix, every remote coordination command failed `action_not_allowed`; before the response fix, the daemon test compared the local channel ID with the remote one; before the parser fix, an out-of-range `self_request` reached the writer. All three tests now pass.

## Platform limits and known limits

- Linux native tests, including the real-server/real-daemon acceptance inside a disposable Secret Service, are the evidence here. macOS ARM64 and Windows x64 are strict cross Clippy only; native coordination and lifecycle acceptance remains F-065.
- Proposals and consent, atomic work transfer and leave, live terminal coordinator views, local-channel coordination, archive clearing coordination and encryption are outside F-034 (F-035–F-038, S07, S4-R7).
- The server publishes one hint after a commit but does not retry a failed hint; the polling fallback recovers a dropped hint, as with F-025.
- Coordination read state is not cached locally; every command reads the server first and then submits with the revision it read. A server-side change between the read and the mutation is refused `stale_revision` rather than silently applied.

Verdict: clean
