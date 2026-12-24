# F-033 working review, pass 1 (DeepSeek microscope)

Reviewed: the working tree on `sprint/s06` over `cc47181`, including eight new source/test files. The tracked diff over `cc47181` is 33 files (+3312/−254); the new files are `src/claims.rs`, `src/schema_010.sql`, `src/server/claims.rs`, `src/server/routes/claims.rs`, `src/server/schema/008_claims.sql`, `src/server/work.rs`, `tests/server_claims.rs` and `tests/claims.rs`. `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already modified by other sprint work and are outside this story; this pass did not edit them, any ledger, `AS_BUILT.md`, `docs/sprints/as-built/` or `.claude/plans/`. `docs/sprints/as-built/S06/F-033.md` was not written (the integrator owns it).

Scope: every F-033 acceptance clause, S6-R1 to S6-R5, plus stale state, concurrent writes, failed operations, crash recovery, redaction and unsupported platforms across the full diff.

## Findings fixed in this pass

1. **High: the session grant did not allow the new actions, so every remote claim/renew/release/effect command failed `action_not_allowed` before reaching the claim path.** `src/session.rs` `ACTIONS` now includes `claim`, `renew`, `release`, `effect_record` and `effect_resolve`; the local fail-closed test and the real-daemon acceptance test both pass.
2. **High: the CLI exit map did not know the new codes, so `effect_uncertain` and the other claim refusals exited 2 instead of 6.** `src/cli.rs` `service_exit_code` now maps `claim_held`, `lease_superseded`, `lease_expired`, `effect_uncertain` and `invalid_effect_state` to 6; `src/domain.rs` already carried the same mapping.
3. **Medium: an interrupted external effect became `uncertain` only in the local journal and was never reported, so a restart could not resolve it and the server could grant a claim the client would then refuse.** `src/claims.rs` gains `uncertain_effects`; `src/service.rs` adds `background_effect_reports`, which submits one `RecordEffect` (`uncertain`) per unresolved effect whose lease is still active, after startup promotion and lease renewal. The local hold applies even when the report cannot be made. The real-daemon test proves the effect is reported, blocks a claim with `effect_uncertain`, resolves with `not_started` and then grants a fresh claim.
4. **Low: the backup migration fixture dropped only the schema-7 objects.** `tests/backup.rs` now drops the 008 tables before rewriting the set as schema 6, and the restored schema assertion is 8.
5. **Low: the readiness/version assertions still expected the old schemas.** `tests/support/server.rs`, `tests/server.rs`, `tests/auth.rs`, `tests/backup.rs` and `tests/service.rs` now expect server 8 and local 10; `tests/journal_schema.rs` upgrades the schema-1 fixture to 10, refuses 11, asserts the claim tables/indexes and that local 11 stays unused.
6. **Low: the Linux-only acceptance helpers became dead code on Windows.** `tests/claims.rs` gates `kill`, `lease_state` and `effect_phase` with `cfg(target_os = "linux")`; Windows and macOS strict cross Clippy are clean.

## Acceptance trace through the full diff

- **Race two devices for one message.** `tests/server_claims.rs::race_two_devices_reject_superseded_replies_and_hold_uncertain_effects` creates one agent with two open sessions on two devices, races `POST /v1/channels/{id}/messages/{id}/claim`, and asserts exactly one 201 and one 409 `claim_held` with the winner's agent ID and server expiry, one active row and fencing 1; the losing racer consumes no fencing number. The single writer arbitrates inside `BEGIN IMMEDIATE`; `claims_one_active` is the database backstop.
- **Reject superseded replies.** The loser replies naming fencing 1 from the wrong device → 409 `lease_superseded`; the winner replies naming its fencing → 201. A reply without a lease while the winner holds → 409 `claim_held`. A reply to a later clarification in the claimed thread, without a lease, → 409 `claim_held` naming the root holder (S6-R4). `src/server/messages.rs` checks both `reply_to` and the thread root; unit tests cover the resolution exception and the later-clarification case.
- **Require inspection of uncertain external effects.** The winner records `intent`, `started`, then `uncertain`, releases, and a new claim → 409 `effect_uncertain`; `effect resolve` with `not_started` lets a new claim succeed with fencing 2. The daemon acceptance test adds a real restart: the interrupted effect is promoted locally, reported on start, blocks the next claim and resolves from the recording agent's live session.
- **Entitlement and visibility.** `src/server/claims.rs` allows the current work holder, the message recipient when the work is unassigned, or any active member other than the requester for a broadcast; a message below `visible_from_seq`, another organisation or a non-member gets the uniform 404. Unit tests and `tests/server_claims.rs::entitlement_visibility_replay_and_operation_conflict` cover this.
- **Replay and conflict.** A byte-identical claim request replays one lease; a changed payload is 409 `operation_conflict`. The account-keyed `mutation_receipts` lookup is scoped by caller account and organisation, and `GET /v1/operations/{id}` tries `message_receipts` first, then mutation receipts with `kind`. A receipt is readable only by the acting account; an operator receipt with no agent is readable by its account and 404 for another (S6-R2).
- **Fencing and expiry.** Numbers come only from `claim_fencing_counters`, never `MAX(fencing)`, so S07 retention cannot reuse a number. An expired active row is marked `expired` before a new grant; the next grant increments. Renewal and release bounds and idempotency are unit-tested, as are counter monotonicity across release, expiry and revocation. A same-agent same-session claim returns the existing lease idempotently without a new fencing number.
- **Effects.** Phases move forward only (`intent` → `started` → `completed` or `uncertain`); `completed` is terminal; an invalid transition is 409 `invalid_effect_state`. The effects route requires `session_id` and `fencing` and checks them like renew/release (S6-R5); a superseded lease is 409 `lease_superseded`, a missing field is 400 `invalid_payload` and a closed session is 409 `session_closed`. Resolution authority is the recording agent with a live session on the caller's device or a channel admin; another member gets 403 `forbidden`. The effect reference and resolution are never logged or echoed outside the documented `effect_ref` error extra.
- **Work ownership.** `work_id = thread_id` (the root question's message ID) in `work_assignments`, revision 1, holder = root recipient or NULL for a broadcast; inserted in the same publish transaction. A standalone status has no work row. Migration 008 backfills every committed root question; `src/server/work.rs` unit tests and `src/server/migrate.rs` upgrade/backfill/failed-migration tests cover it. Work ownership stays separate from transient claims and immutable authorship (S6-R1, S6-R3).
- **Local schema 10.** `claim_leases` and `claim_effect_intents`; start renews active leases, marks a failed renewal expired locally, promotes interrupted intents to `uncertain`, and `channel stop` releases leases in the background without blocking. Local channels fail closed with exit 2 `unsupported` and write nothing; the daemon test asserts no lease or effect row is written.
- **Digest compatibility.** The publish digest appends `lease_id`/`fencing` only when present, so an S04 reply replays unchanged; unit tests cover the conditional digest and a named lease that does not block a resolution but is still fencing-checked.
- **Privacy and portability.** Logs, errors, receipts and JSON carry IDs, integers and state words only; no effect reference, subject, body, name or token is logged. The code uses portable std APIs; Unix-only assertions are `cfg`-gated. No environment-gated test hook was added to the production binary (R1).

## Retests and evidence

Focused story tests:
- `cargo test --locked --test claims` — 2 passed, 0 failed (local fail-closed on every platform plus the disposable-Secret-Service claim/renew/release and uncertain-effect restart acceptance).
- `cargo test --locked --test server_claims` — 3 passed, 0 failed.
- `cargo test --locked --test journal_schema` — 2 passed, 0 failed.
- `cargo test --locked --bin postquay server::claims` — 16 passed, 0 failed.
- `cargo test --locked --bin postquay server::messages` — 24 passed, 0 failed.
- `cargo test --locked --bin postquay server::work` — 3 passed, 0 failed.
- `cargo test --locked --bin postquay journal` — 45 passed, 0 failed.
- `cargo test --locked --bin postquay server::migrate` — 31 passed, 0 failed.
- `cargo test --locked --bin postquay claims` — 4 passed, 0 failed (local projection).

Regression and integration:
- `cargo test --locked` — 927 passed, 0 failed across 35 test binaries.

Static and full gate:
- `cargo fmt --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — clean.
- `python3 scripts/verify.py` — exit 0; sprint and skills checks, Python tests, fmt, native Clippy, build, 927 Rust tests and `git diff --check` all passed.

Before the session-action fix, every remote claim command failed `action_not_allowed`; before the exit-map fix, the uncertain hold exited 2 instead of 6; before the startup-report fix, the restart acceptance could not resolve the interrupted effect. All three tests now pass.

## Platform limits and known limits

- Linux native tests, including the real-server/real-daemon acceptance inside a disposable Secret Service, are the evidence here. macOS ARM64 and Windows x64 are strict cross Clippy only; native claim/lifecycle acceptance remains F-065.
- The daemon reports an uncertain effect to the server only while its lease is still locally active. If the lease expired before restart, the local hold still refuses a new claim, but the server-side effect row stays at its last phase; resolving it through the CLI is then refused by the server until a later story reconciles expired-lease effects. This is a bounded gap, not a repeated external action.
- Coordinator roles, transfer/leave, live terminal views, local-channel claims, encryption at rest and claim-row retention are outside F-033 (F-034 to F-038, S07, S08).

Verdict: clean
