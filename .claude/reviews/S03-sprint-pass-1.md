# S03 sprint review, pass 1

Reviewed revision: `sprint/s03` at `1d441ed`, cumulative diff `456666e..1d441ed` (`s02..HEAD`), working tree clean. Read `.claude/WORKFLOW.md`, `CLAUDE.md`, the sprint-review and verify commands, `CURRENT_SPRINT.md`, `SPRINT_PLAN.md`, the S03 acceptance entries in `docs/hld/16-development-backlog.md`, the six plans and `S03-design-rulings.md`, every S03 as-built entry and every `F-0{18,19,20,21,22,64}-working-pass-*.md`. No source, documentation, ledger, plan or as-built file was changed; this review is the only new file.

## Scope

| F-ID | Story | Status | As-built | Acceptance evidence |
|---|---|---|---|---|
| F-018 | Rust server and SQLite event log | done | `docs/sprints/as-built/S03/F-018.md` | `tests/server.rs` 12 tests; 20 migration tests; concurrent-append, crash-child, readiness, SIGTERM/SIGKILL, lock and permission tests |
| F-019 | Sign-in and device credentials | done | `docs/sprints/as-built/S03/F-019.md` | `tests/auth.rs` 14; `tests/credential_store.rs` 1 with the disposable Secret Service running natively; `tests/journal_schema.rs` 2; expiry, renewal, reuse, replay, locked store, logout and redaction |
| F-020 | Organisation and administrator grants | done | `docs/sprints/as-built/S03/F-020.md` | `tests/server_tenancy.rs` 8; two tenants, revoked device, cross-tenant 404 parity, last human admin, bootstrap recovery and secret sweep |
| F-021 | Private invitations and team-open membership | done | `docs/sprints/as-built/S03/F-021.md` | `tests/server_membership.rs` 8; two redemptions, duplicate names, team-open join, expired invite, wrong account, restart and the R11 exit scenario |
| F-022 | Profile and channel registry | done | `docs/sprints/as-built/S03/F-022.md` | `tests/profiles.rs` end-to-end; service/worker responsiveness, isolation, reconciliation, deferred-reply and secret-sweep tests |
| F-064 | Attribute live agent sessions to users and devices | done | `docs/sprints/as-built/S03/F-064.md` | `tests/attribution.rs` 7; `tests/session.rs` 13; `tests/tui.rs` 7; sessions, immutable attribution, roster, rename/assign, labels, offline state and cross-tenant isolation |

All six stories are `done` in `CURRENT_SPRINT.md`, `BACKLOG.md`, `AS_BUILT.md` and `SPRINT_TRACKER.md`. `python3 scripts/sprint_workflow.py status` prints `S03 · 6 stories · 65 total`, `in-progress 0`, `done 24` and `Ready: none`.

## Diff and compatibility

- **Server migrations.** `src/server/migrate.rs:16-22` lists 001-005 in order with `SCHEMA_VERSION = 5`. `cargo test --locked --bin postquay migrate::tests` passed 20 tests, including a blank install, 1→5, 2→5 (dropping the org-less credentials), 3→5, 4→5, failed-migration rollback and the newer/unversioned/foreign/incomplete refusal paths. Each schema file was created in its own story commit and never edited later (`git log --oneline -- <schema file>`), so no migration was renumbered.
- **Local journal.** `src/schema.sql` is unchanged from S02 (`git diff s02..HEAD -- src/schema.sql` is empty). `src/journal.rs:19-24` lists local migrations 1-4 with `SCHEMA_VERSION = 4`. `cargo test --locked --test journal_schema` passed 2 tests, including the committed `tests/fixtures/journal_schema1.sqlite` (`user_version` 1, no rows) upgrading to 4 through the real daemon across restarts. Unit tests cover 1→4, 2→3, 3→4, a refused version 5, unversioned nonempty and incomplete journals, and failed-migration rollback.
- **IPC.** `PROTOCOL_VERSION` remains 1 (`src/ipc/mod.rs:11`); the envelope is unchanged and the new commands are additive. Deferred remote commands use an 80 s per-connection read budget while local commands keep 2 s (`src/ipc/mod.rs:16-21`, `src/service.rs`), and `tests/service.rs` passed 27 tests. An old client against the new daemon still uses the version-1 commands it knows; a new CLI against an old daemon gets the documented unsupported or invalid-request result.
- **CLI exit codes.** Existing codes are unchanged; the new codes are wired in `src/domain.rs:457-498` and `src/cli.rs:1298-1338`. One plan deviation is recorded as Low 2 below.
- **Data compatibility.** Server 003 deliberately drops org-less credentials (documented forced re-login); 004 adds the channel columns, agents, names, memberships and invitations; 005 adds only `agent_sessions`. Local 3 adds the channel/profile/remote columns and indexes; local 4 adds `NOT NULL DEFAULT 'unknown'` message attribution columns. No migration was renumbered or rewritten after its story.
- **Interface compatibility.** Every non-health server route is `PreAuth` or `Tenant` (`src/server/http.rs:90-265`), the route-table and unauthenticated-401 tests pass, cross-tenant reads and writes return the same 404 body as a random ID (`tests/server_membership.rs:717`, `tests/server_tenancy.rs:447`), and no file endpoint exists.

## Sprint exit demonstration

Commands and results on the reviewed tree:

1. `cargo test --locked --test server_membership cross_tenant_lookups_are_uniform_404_and_the_exit_scenario_holds -- --exact --nocapture` — `1 passed; 0 failed`.
2. `cargo test --locked --test server_membership private_channel_invitation_preview_redeem_and_reads -- --exact --nocapture` — `1 passed; 0 failed`.
3. `cargo test --locked --test server_membership` — `8 passed; 0 failed`.
4. `cargo test --locked --test attribution` — `7 passed; 0 failed`.

The tests spawn the real `postquay serve` binary on `127.0.0.1:0` with a disposable data directory, synthetic TOML config and the in-test ES256 OIDC issuer from `tests/support/oidc.rs`. In the exit test, organisation A has two registered accounts/devices (host-a and host-b); A creates a private `pilot` channel, invites B by account with the reserved agent `builder`; B previews and redeems, then reads channel detail, roster and events. Organisation B's account gets 404 `not_found` for the channel, roster, invitations and events, byte-identical to a random UUID; `GET /v1/channels` does not list the channel; the same account with a B-pinned token also gets 404; `/v1/channels/{id}/files` is 404 because no file endpoint exists. No real credentials, identity provider, keyring or share was used.

## Verify

- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `cargo test --locked` — 496 passed, 0 failed across 16 `test result: ok` lines: 374 unit, 10 CLI, 14 auth, 10 lifecycle, 2 `credential_store` runs (parent and disposable Secret Service child; the child ran natively with no `SKIPPED` line), 2 `journal_schema`, 2 `profiles` runs (parent and child), 12 `server`, 8 `server_membership`, 8 `server_tenancy`, 27 `service`, 13 `session` and 7 TUI. Two re-exec children repeat a test name, so there are 494 distinct tests.
- `python3 scripts/verify.py` — exit 0; the prepared `.venv/bin/python scripts/verify.py` (Textual 7.5.0) also exited 0. The workflow check reports S03 with 6 stories, 24 done and no ready queue; 22 skills are in sync; 10 workflow unit tests passed; 5 Python preview tests passed with 1 skipped; formatting, strict Clippy, locked build, the full test suite and the diff checks passed.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — exit 0. Both cross-target runs are static checks only.

## Interactions checked

- **F-020 device grant revoke vs F-064 sessions.** Revocation is enforced on the next request and heartbeat, but roster status is not updated; recorded as Medium 1.
- **F-021 membership revoke vs roster and sessions.** There is no production channel-membership revoke route in S03; organisation member disable/remove does not end sessions, and the roster's membership join does not filter state; recorded as Medium 1's bounded-staleness case. The earliest-row selection is recorded as a residual for S07.
- **F-022 profile logout vs open sessions and workers.** Logout stops the profile worker and revokes credentials; open server sessions age to offline by `last_seen`, and a re-login reuses the same device and session row (`create_session` refreshes the existing row). No defect found, but no client entry point creates sessions (residual).
- **Refresh rotation under concurrent worker requests.** One standard-library worker per signed-in profile serialises refresh and remote calls; `call_with_token` clears the cached access token and performs exactly one refresh on a 401, and the rotated secret is persisted before use. There is no concurrent rotation within a profile; a lost response after rotation forces re-login, as documented.
- **Credentials and labels in logs.** The real-binary redaction tests (`tests/auth.rs:880`, `tests/server_membership.rs:956`, `tests/attribution.rs:607`) pass; the server log middleware emits only method, matched route, status and latency (`src/server/http.rs:741-758`). No credential or label appeared in the captured output, journal or database.

## Issues

### Medium 1: roster status ignores an administrative device-grant revocation

`src/server/roster.rs:79-95` builds each row from `agent_sessions` joined to `devices` and passes only `devices.revoked_at` as the device-revocation input; `src/server/sessions.rs:125-146` treats a row as offline only when `ended_at`, `revoked_at` or that `devices.revoked_at` is set. The only production revocation is F-020's `POST /v1/admin/devices/{device_id}/revoke`, which sets `device_org_grants.state = 'revoked'` and revokes credentials in `src/server/tenancy.rs:582-603` but does not set `devices.revoked_at` or end `agent_sessions`. The roster test `src/server/roster.rs:580` sets `devices.revoked_at` directly, a column no production route writes; `src/server/sessions.rs:1267` covers create-session refusal for both cases but not roster status.

Failure scenario: A and B are in one channel with open sessions; A revokes B's device grant. B's next heartbeat is 401 `device_revoked`, but A's immediate `GET /v1/channels/{id}/roster` still shows B `active` (last_seen ≤60 s) and the TUI shows B live; B only becomes `stale` after 60 s and `offline` after 300 s. The same bounded staleness applies after `DELETE /v1/admin/members/{account_id}` marks a membership removed (`src/server/tenancy.rs:528-534`), because the roster's `LEFT JOIN org_memberships` does not filter `state` (`src/server/roster.rs:90-91`). The plan says device-revoked rows are always offline (`.claude/plans/F-064-design.md:40`).

Fix: join `device_org_grants` for the session's `(device_id, org_id, account_id)` and pass its state to `status_at` as device-revoked, or set `agent_sessions.revoked_at`/`ended_at` in the admin revocation transaction. Add a real-binary test that revokes through `POST /v1/admin/devices/{device_id}/revoke` and then reads the roster.

### Medium 2: a second membership for one account in one channel breaks the client registry

F-021 allows an invitation to an account that already holds an agent in the channel: `src/server/membership.rs:544-564` checks the account and organisation membership but not an existing channel membership, and redemption inserts a second membership at `src/server/membership.rs:878-899`. The read side is not deterministic: `GET /v1/channels` returns one row per membership (`src/server/membership.rs:1082-1087`), `load_channel_access` uses a bare `query_row` with no order (`src/server/membership.rs:1389-1395`), and `channel_membership` takes the earliest row including a revoked one (`src/server/membership.rs:1362-1366`). F-022's adoption is worse: `src/bindings.rs:745-746` returns an existing channel by remote ID before inserting the new membership, and `src/service.rs:2710-2726` counts duplicate names and reports `ambiguous_remote_channel` when a not-yet-local channel appears twice.

Failure scenario: A creates remote `pilot` with agent `infra` through the CLI; an admin invites A again with agent `builder`; A redeems. `src/service.rs:3367-3382` reports success with the new agent ID, but `adopt_remote_channel` returns the existing local channel without adding the `builder` membership, so `postquay bind PATH --channel pilot --agent builder --profile eng` fails `unknown_agent` (`src/bindings.rs:218`). If the account had no local row, `channel list --all` reports `ambiguous_remote_channel` for the single channel because the server lists it twice. `GET /v1/channels/{id}` may also return the invited membership's role and `visible_from_seq` instead of the creator's, depending on row order. This is the F-021 pass-1 note 4 edge case that was recommended for F-064 but not fixed.

Fix: either refuse a second active membership per `(channel, account)` on invite creation/redemption (returning the existing membership for the same agent), or make the client dedupe by `remote_channel_id`, choose the profile's agent deterministically, and make the read routes agent-specific or ordered. Add tests for two memberships in one channel, the CLI second join and bind, and `channel list --all` with duplicate remote rows.

### Low 1: rename and assign accept a channel admin, while the plan says `AuthContext.role`

`src/server/agents.rs:77` and `:211` call `membership::require_channel_admin`, which allows an organisation admin or a channel admin (`src/server/membership.rs:1458-1471`). The approved plan says rename and assign are "admin-only operator actions ... using `AuthContext.role`" (`.claude/plans/F-064-design.md:48`), i.e. the organisation role; `docs/coordination.md:23` says "An organisation admin can rename...". A channel admin who is an organisation member can therefore rename and reassign agents, including assigning another member's agent to themselves. The test `src/server/agents.rs:747` only covers a channel member, not a channel admin. Decide whether channel admins are intended; if not, check `context.org.role.is_admin()` and add a test; if yes, update the plan and docs and test it.

### Low 2: `credential_store_unavailable` exits 4, while the approved plan says 5

`src/domain.rs:465` and `src/cli.rs:1305` map `credential_store_unavailable` to 4; `docs/agents.md:55` also says 4. The F-022 plan (`.claude/plans/F-022-design.md:52`) lists it as exit 5 (authentication/storage failure). The implementation is internally consistent, but a script following the approved contract would treat a locked store as retryable availability. Decide the code and align the plan and docs; no code break was observed.

### Low 3: the F-064 as-built omits two known limitations

`docs/sprints/as-built/S03/F-064.md:22` says the TUI shows `@agent · user@host` but does not state that profile-channel TUI roster rows carry `unknown` labels until S04 fetches the server roster (recorded in F-064 working pass 3, line 76, and `docs/system.md:75`). It also omits that session-row retention and cleanup are deferred to S08. The evidence list and test counts are otherwise accurate.

### Low 4: rename can take a name reserved by a pending invitation

`src/server/agents.rs:110-130` checks `channel_agent_names` for active and retired collisions but not pending `invitations.reserved_agent_name`. An admin can rename an agent to a name a pending invite reserves; the invite then fails `agent_name_taken` at redemption and remains pending until expiry. The F-021 name-allocation rule says pending reservations are checked against `channel_agent_names` inside the same writer transaction (`.claude/plans/F-021-design.md:23`). Either check the reservation in rename and return a stable conflict, or document that an admin rename wins and the invite must be reissued.

### Low 5: `after_seq` remains inclusive

`src/server/membership.rs:1246` uses `seq >= ?2`; the F-021 plan specifies an inclusive page, and F-024 owns cursors. A client resuming from its last seen sequence receives that event again. Record this for F-024 (rename to exclusive or document the duplicate) rather than changing it in S03.

## Residual gaps

- F-065 remains the home for native macOS and Windows server, Keychain/Credential Manager, browser, PTY and TUI acceptance. This review ran Linux natively; Windows x64 and macOS ARM64 are strict cross-target Clippy static checks only.
- S08 owns session-row retention and cleanup, as well as server-side history trimming; `agent_sessions` rows and ended/revoked history currently accumulate.
- No client entry point creates or heartbeats a server `agent_session` in S03: `src/client`, `src/workers.rs`, `src/service.rs` and `src/cli.rs` contain no `POST /v1/sessions` call; sessions are exercised through the HTTP API in `tests/attribution.rs`. `postquay roster` will show no server sessions until F-023 wires remote send and session lifecycle. The plan's acceptance is server-side, so this is recorded as a gap, not a defect.
- The `channel_membership` earliest-row selection remains latent for S07's leave and revoke work; with two active memberships the read path is deterministic only by insertion order today.
- No live deployment, TLS/Caddy, backup/restore drill, PostgreSQL, file endpoint or real identity provider was exercised; all data is synthetic and disposable.

Verdict: changes requested
