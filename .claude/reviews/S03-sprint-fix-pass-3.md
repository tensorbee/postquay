# S03 sprint review fix, pass 3 (implementer)

Reviewer: DeepSeek (owner `deepseek`), implementer. Reviewed: working tree on `sprint/s03` at `1d441ed` plus this fix diff, against `.claude/reviews/S03-sprint-pass-2.md` (coordinator, `Verdict: changes requested`), the plans `.claude/plans/F-020-design.md`, `F-021-design.md`, `F-022-design.md`, `F-064-design.md`, `S03-design-rulings.md`, `docs/retention.md` and `docs/removal.md`. I did not touch the ledgers, plans, `.claude/plans`, `docs/sprints/BACKLOG.md`, `SPRINT_PLAN.md`, `CURRENT_SPRINT.md`, `SPRINT_TRACKER.md`, `AS_BUILT.md` or `docs/sprints/as-built/` (the coordinator's existing edit to `docs/sprints/as-built/S03/F-064.md` is untouched). No sub-agents and no writing Git commands were used. All test data is synthetic and disposable.

## Scope of this fix

Exactly the required items: Medium 1, Medium 2, Medium 8, Low 3, Low 4 and Low 6. Low 5 stays with the coordinator; Low 7 stays with F-024. `after_seq` semantics (`seq >= ?2` in `membership::channel_events`) are unchanged, and no server migration, schema or `user_version` changed. No environment-gated test hooks were added (ruling R1); remote network I/O stays on the per-profile workers and the service thread is still the only journal writer (`bindings::adopt_remote_channel` is called only from `service.rs` `complete_join` and `apply_reconcile`).

## Changed files

| File | Change |
|---|---|
| `src/server/tenancy.rs` | `revoke_device` ends the device's open sessions in the organisation; `patch_member` (disable/remove) and `delete_member` end the account's open sessions there, all inside the existing writer transaction. Two private helpers `end_device_sessions`/`end_account_sessions`. Tests added. |
| `src/server/roster.rs` | Roster query now derives `grant_active` (active `device_org_grants` for the session's device/org/account) and `membership_active` (active `org_memberships`), and a row whose grant or membership is inactive is always `offline`. Test added. |
| `src/server/agents.rs` | Rename and assign require an organisation admin via `AuthContext.role` (`forbidden` otherwise); rename refuses a name reserved by a pending unexpired invitation; assign refuses a non-active membership with 409 `membership_revoked` and resets `visible_from_seq` to head+1 (`from_join`) or 1 (`full`). Tests added. |
| `src/server/error.rs` | New `AuthError::MembershipRevoked` → code `membership_revoked`, 409, fixed description; status and redaction tests extended. |
| `src/bindings.rs` | `adopt_remote_channel` adds the agent membership to an existing local channel for the same `remote_channel_id` idempotently instead of returning early; a read-only fast path keeps reconciliation from opening a write transaction for a known channel with no new agent. |
| `src/service.rs` | `apply_reconcile` counts distinct remote channel IDs per name, so one channel listed once per membership is adopted as one channel (both memberships) and no longer reported `ambiguous_remote_channel`. Test added. |
| `src/domain.rs`, `src/cli.rs` | `credential_store_unavailable` moves from exit 4 to exit 5 in both mappings; `invite_error` passes the new `membership_revoked` remote code through (exit 5). Tests updated. |
| `tests/attribution.rs` | Two real-binary tests: device revoke through the admin route, and member disable/remove, each then reading the roster and the server database. |
| `README.md`, `docs/agents.md`, `docs/system.md`, `docs/coordination.md`, `docs/digitalocean.md`, `docs/experience.md`, `docs/removal.md` | Behaviour and exit-code wording for the six fixes. |

## Findings and fixes

### Medium 1: revoked grant or disabled membership left sessions live

- **Fix.** `revoke_device` now runs `UPDATE agent_sessions SET revoked_at = ? WHERE org_id = ? AND device_id = ? AND ended_at IS NULL AND revoked_at IS NULL` in the same `BEGIN IMMEDIATE` transaction that revokes the grant, refresh credentials and access tokens. `patch_member` to `disabled`/`removed` and `delete_member` run the equivalent account-scoped update. The roster additionally treats any open session whose `device_org_grants` row is not active, or whose `org_memberships` row is not active, as `offline`, so a surviving row can never read live.
- **Tests.** `src/server/tenancy.rs::tests::revoking_a_device_grant_ends_its_open_sessions_in_that_organisation` (target device ended; another device of the same account and another organisation untouched); `src/server/tenancy.rs::tests::disabling_or_removing_a_member_ends_its_open_sessions_in_that_organisation` (disable ends, re-enable plus fresh session then remove ends); `src/server/roster.rs::tests::an_inactive_grant_or_membership_reads_offline` (inactive grant, then inactive membership, both `offline`, the admin row still `active`); `tests/attribution.rs::revoking_a_device_through_the_admin_route_ends_its_session_and_the_roster_drops_it` (real `postquay serve`; `POST /v1/admin/devices/{id}/revoke` → 204, the database shows `revoked_at` set, `GET .../roster` returns one row, the next `/v1/session` is 401 `device_revoked`); `tests/attribution.rs::disabling_or_removing_a_member_ends_its_sessions_and_the_roster_drops_them` (PATCH disabled → 200, session revoked, roster one row, 403 `account_disabled`; re-enable, new session, DELETE → 204, session revoked, roster one row).
- **Behaviour note.** Because the same transaction ends the sessions, the roster omits them by default (`ended_at IS NULL AND revoked_at IS NULL`), as the plan says; the `offline` treatment is the defence-in-depth path tested at unit level.

### Medium 2: a second join did not add the agent to the existing local channel

- **Fix.** `bindings::adopt_remote_channel` opens one transaction, looks up the channel by `(profile_id, remote_channel_id)`, creates it only when absent, and then inserts the agent and the membership with `ON CONFLICT ... DO NOTHING` for either path. A second invite redeem by the same account now adds `builder` to the existing local `pilot` row. `apply_reconcile` dedupes rows by remote channel ID so the same channel listed once per membership is adopted as one local channel with both memberships, while two different remote channels sharing a name still report `ambiguous_remote_channel`.
- **Test.** `src/service.rs::tests::a_second_join_adds_the_agent_to_the_existing_local_channel` calls `complete_join` twice (plus an idempotent replay), asserts one local channel, both memberships with their `visible_from_seq`, then runs `apply_reconcile` with two summaries for one remote channel and asserts no ambiguity and two adopted memberships.

### Medium 8: reassignment exposed earlier history and reinstated a revoked membership

- **Fix.** `agents::assign` reads the channel membership state and returns 409 `membership_revoked` when it is not `active`; the update no longer forces `state = 'active'`. It computes `visible_from_seq` from `channels.history_policy` and the head read in the same transaction: `1` for `full`, `head_seq + 1` for `from_join`, so the new account never reads the previous holder's events or attribution snapshots.
- **Tests.** `src/server/agents.rs::tests::assign_resets_visible_from_seq_and_refuses_an_inactive_membership` (revoked membership → `MembershipRevoked`, account and `visible_from_seq` unchanged; after reactivation `visible_from_seq == head + 1` with head 2; a `full` channel keeps `1`).
- **Documentation.** `README.md`, `docs/system.md`, `docs/coordination.md`, `docs/agents.md`, `docs/digitalocean.md` now state the visible-history rule and the 409.

### Low 3: rename and assign accepted a channel admin

- **Fix.** Both actions now check `context.org.role.is_admin()` after `require_active_member` and the org-scoped channel lookup (so a cross-tenant caller still gets 404 `not_found`, not 403). `require_channel_admin` remains for invitation creation, which the F-021 plan allows channel admins to do.
- **Test.** `src/server/agents.rs::tests::a_channel_admin_who_is_not_an_organisation_admin_is_forbidden` promotes the member's channel membership to `admin` and asserts rename and assign both return `AuthError::Forbidden` and nothing changed. The pre-existing plain-member and cross-tenant assertions still pass.
- **Documentation.** `docs/coordination.md`, `docs/system.md`, `docs/agents.md`, `docs/digitalocean.md` state the organisation-admin requirement.

### Low 4: `credential_store_unavailable` exited 4

- **Fix.** `domain::ErrorBody::exit_code` and `cli::service_exit_code` now map `credential_store_unavailable` to 5, matching plan F-022 (authentication/storage failure). `docs/agents.md` moves it to the exit-5 group.
- **Tests.** `domain::tests::identity_and_operation_errors_keep_documented_exit_codes` asserts 5 for both `ErrorBody::new` and the remote pass-through; `cli::tests::maps_documented_service_exit_codes` asserts 5. No other test depended on the old 4.

### Low 6: rename ignored a pending invitation reservation

- **Fix.** `agents::rename` checks `invitations` for `state = 'pending' AND reserved_agent_name = ? AND expires_at > now` inside the same transaction and returns 409 `agent_name_conflict`; an expired pending invitation no longer blocks the name.
- **Test.** `src/server/agents.rs::tests::rename_refuses_a_name_reserved_by_a_pending_unexpired_invitation` creates a real reservation through `membership::create_invitation`, asserts the conflict and that the current name is unchanged, then expires the invitation and asserts the rename succeeds.

## Interactions rechecked

- **Single writer.** The session-ending updates run on the writer's `Transaction` in `tenancy.rs`; `adopt_remote_channel` is reached only from the service thread (`complete_join`, `apply_reconcile`); workers still own all remote I/O.
- **Assign and history.** `assign` ends the previous account's sessions before appending `agent_assigned`, so a new session must be created by the new account; the new membership's `visible_from_seq` equals the `agent_assigned` sequence under `from_join`.
- **Roster and revocation.** Revoked sessions are omitted by default; a row kept by an inactive grant/membership reads `offline`; the admin's own row still reads `active`.
- **Retention.** `docs/retention.md` still defines `visible_from_seq` as a visibility boundary, not a trim; no retention code or wording changed.
- **Error surface.** The new server code `membership_revoked` (409) is mapped to client exit 5 through the existing `membership_revoked` entry in `domain`/`cli`, documented in `docs/agents.md` and `docs/digitalocean.md`, and carries no secret material.
- **`after_seq`.** `membership::channel_events` is untouched (`seq >= ?2`), so F-024 keeps ownership of the inclusive-cursor decision.

## Retests (exact commands and counts)

On the fixed tree:

1. `cargo test --locked --bin postquay server::roster::` — `test result: ok. 8 passed; 0 failed`.
2. `cargo test --locked --bin postquay server::tenancy::` — `test result: ok. 13 passed; 0 failed`.
3. `cargo test --locked --bin postquay server::agents::` — `test result: ok. 12 passed; 0 failed`.
4. `cargo test --locked --bin postquay a_second_join_adds_the_agent_to_the_existing_local_channel` — `test result: ok. 1 passed; 0 failed`.
5. `cargo test --locked --bin postquay identity_and_operation_errors_keep_documented_exit_codes` — `test result: ok. 1 passed; 0 failed`.
6. `cargo test --locked --bin postquay maps_documented_service_exit_codes` — `test result: ok. 1 passed; 0 failed`.
7. `cargo test --locked --bin postquay maps_documented_statuses_and_codes` — `test result: ok. 1 passed; 0 failed`.
8. `cargo test --locked --test attribution` — `test result: ok. 9 passed; 0 failed`.
9. `cargo fmt --check` — exit 0.
10. `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
11. `cargo test --locked` — 16 `test result: ok` lines, **505 passed, 0 failed** across: 381 unit, 9 attribution, 14 auth, 10 CLI, 2 `credential_store` runs (parent and disposable Secret Service child), 2 `journal_schema`, 10 lifecycle, 2 `profiles` runs (parent and child), 12 server, 8 `server_membership`, 8 `server_tenancy`, 27 service, 13 session and 7 TUI. The baseline was 496; the 9 new tests are the ones named above.
12. `python3 scripts/verify.py` — exit 0. Workflow check: `S03 · 6 stories · 65 total`, `in-progress 0`, `done 24`, `Ready: none`; `sync_agent_skills: 22 skills in sync`; 10 workflow unit tests OK; 5 Python preview tests OK with 1 skipped; formatting, strict Clippy, locked build, the full suite and the diff checks passed.
13. `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — exit 0.
14. `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — exit 0.

## Platform limits and residual gaps

- Native evidence is Linux x86_64 only. Windows x64 and macOS ARM64 are strict cross-target Clippy static checks; no native server, credential-store, PTY or TUI run happened there. F-065 owns that acceptance.
- The `tests/profiles.rs` end-to-end test ran inside the disposable `dbus-run-session` + `gnome-keyring-daemon` child (the second `1 passed` line); no real keyring, identity provider, hostname or agent message was used. The new real-binary tests use the in-test OIDC issuer and a disposable data directory.
- A redeem that commits remotely but fails the local write for a channel that is *already* local is still not repaired by `channel list --all`: the worker does not fetch an agent for a known remote channel, so reconciliation skips it. The direct `channel join` path (fixed here) adds the membership; this narrower recovery gap predates the fix and is recorded as a residual, not part of the required items.
- `agent_sessions` rows still accumulate; S08 owns retention and cleanup.
- No live deployment, TLS endpoint, PostgreSQL, file endpoint or real identity provider was exercised.

Verdict: clean
