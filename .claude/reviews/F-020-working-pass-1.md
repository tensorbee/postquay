# F-020 working review, pass 1 (owner deepseek)

Reviewed the F-020 working tree against `19cd4e6` (F-018 and F-019 integrated) and the
approved [F-020 plan](../plans/F-020-design.md) with binding rulings R1–R12 in
[S03 design rulings](../plans/S03-design-rulings.md). The review covers the new
`src/server/schema/003_tenancy.sql`, `src/server/{context,tenancy}.rs` and
`src/server/routes/`, the changes to `src/server/{auth,config,db,error,http,migrate,mod}.rs`,
the client changes in `src/{cli,client/http,profiles,service}.rs`, the new and changed
tests under `tests/`, and the documentation updates. The pre-existing
`docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` edits are outside this
review.

## Findings

1. **High, refreshed credentials lost the membership role and kind: resolved.** Refresh
   rebuilt the pinned `OrgContext` with `role = member` and `kind = human` instead of the
   current membership values. An administrator who refreshed became a non-admin in the
   new credential, and a workload identity was reported as human. Refresh now selects
   `m.role`, `m.kind` and `m.state` in the same transaction and parses them into
   `OrgContext`. New unit test `refresh_preserves_the_membership_role_and_kind` proves an
   admin/workload identity survives rotation; the existing rotation test now asserts the
   refreshed access token still reads `/v1/session` as admin/human.

2. **High, a concurrently demoted administrator could still mutate: resolved.** The
   writer transaction previously trusted the request-time role and rechecked only the
   membership state. A caller demoted between token validation and the writer transaction
   could still add a member, revoke a device or change another member. `require_admin_transaction`
   now reads the current role and state inside the transaction and reports a concurrent
   demotion; every mutation refuses it with 403 `forbidden`. The mutual-demotion race still
   returns 409 `last_admin` to the loser because the last-admin guard runs before the
   refusal, preserving the documented outcome and leaving exactly one active human admin.
   New unit test `a_concurrently_demoted_administrator_cannot_add_a_member` proves nothing
   is written; the real-binary concurrent-demotion test still returns one 200 and one 409.

3. **Medium, revoked-grant classification was inconsistent: resolved.** Access-token
   lookup joined `device_org_grants` only when the grant was active, so a revoked grant
   looked absent and a reuse-revoked grant was reported as `device_revoked`. The lookup now
   joins the grant regardless of state and distinguishes an administrator revocation
   (`revoked_by_account_id` set → 401 `device_revoked`) from reuse detection
   (`revoked_by_account_id` NULL → 401 `grant_revoked`), matching refresh. The reuse
   rotation test asserts the reissued access token now fails with `grant_revoked`.

4. **Medium, verified organisation could be saved incompletely: resolved.** The CLI
   accepted an organisation ID without the verified name, and `login_complete` accepted the
   same incomplete pair, so a profile could record only half of the verified organisation.
   The CLI now requires both ID and name from the exchange response before showing and
   saving; `login_complete` requires both or neither. The disposable Secret Service test
   asserts that the profile row stores the verified organisation ID and name and that the
   CLI prints `Verified organisation: Synthetic A (<id>).` before saving.

5. **Low, Windows cross-target test warning: resolved.** The bootstrap integration test
   left `stderr` unused under `cfg(not(unix))`, which failed strict cross-target Clippy.
   The non-Unix branch now consumes both `status` and `stderr`.

6. **Low, stale documentation: resolved.** `docs/digitalocean.md` still described the
   F-019 slice as schema 2 with organisation membership and tenant isolation “later”;
   `README.md` still said schema 2 and claimed no tenant check; and `docs/experience.md`
   said the CLI showed a role that the exchange response does not carry. These now describe
   schema 3, the admin routes, the verified ID/name display and the forced re-login.

## Acceptance trace

1. **Two tenants.** `two_tenants_sign_in_and_only_see_their_own_organisation` starts the
   real binary with organisations A and B, bootstraps one administrator each, signs both
   accounts in and asserts the exchange, `/v1/session` and `/v1/org` report the correct
   organisation, role and kind. A's member list contains only A's bootstrap administrator;
   B's contains only B's.

2. **Exchange resolution.** `exchange_resolves_memberships_and_pre_provisions_people`
   covers no membership (403 `org_membership_required` with the verified issuer and
   subject), one membership (automatic), several memberships without a selection (400
   `organisation_required` listing both organisations), an explicit selection, an admin
   pre-provisioning a person by `{issuer, subject}` before first sign-in, adding by
   `{account_id}`, duplicate membership (409 `member_exists`) and a missing account (404
   `account_not_found`). Unit test `exchange_resolves_none_one_and_several_memberships`
   covers the same resolution paths transactionally.

3. **A revoked device.** `a_revoked_device_fails_the_next_request_and_refresh_while_others_work`
   revokes D2 from D1, gets 401 `device_revoked` from D2's next `/v1/session` and refresh,
   proves D1 and a device in organisation B still work, and checks idempotent 204 and the
   uniform 404 for an unknown device. Unit tests cover the same grant and credential
   revocation.

4. **Deny cross-tenant reads.** `cross_tenant_reads_and_writes_are_uniform_404` has B
   request A's member and device resources and asserts 404 `not_found` with a body
   byte-identical to a random UUID, while A's rows are unchanged and A's device still
   works. Repository tests assert org-scoped listing and lookups.

5. **Deny cross-tenant writes.** The same test has B's administrator attempt PATCH, DELETE
   and device revoke against A's resources, all 404, and checks that body-supplied
   `org_id` is rejected as 400 `invalid_payload` before any lookup. A non-admin in the
   same organisation receives 403 `forbidden`, not 404.

6. **Protect the last human administrator.** `the_last_active_human_administrator_is_protected`
   gets 409 `last_admin` for demote, disable and delete; a workload administrator does not
   satisfy the guard; adding a second human admin allows the demotion; and the demoted
   caller immediately receives 403 on the next admin request. Unit tests cover the same
   cases. `two_concurrent_demotions_leave_exactly_one_human_administrator` proves one 200,
   one 409 and exactly one active human admin. Bootstrap recovery and restart no-op are
   covered by `bootstrap_is_a_no_op_on_restart_and_restores_a_disabled_pinned_admin` and
   the bootstrap unit tests.

7. **Migration 003 and schema.** `migrates_a_version_two_database_and_drops_org_less_credentials`
   starts from a real version-2 database with credentials, proves they are dropped, proves
   `org_id` is mandatory, and checks the new tables and indexes. Version 1→3 and 2→3
   upgrades, blank-database installs, forward-only refusal and incomplete-schema refusal
   are covered. The readiness line reports `schema_version: 3`.

8. **Routes, redaction and client evidence.** `every_route_has_an_auth_class_and_only_health_is_public`
   classifies all 13 routes; `every_tenant_route_returns_401_without_a_token` proves every
   `Tenant` route is guarded and there is no optional org context. The real-binary
   `tokens_and_secrets_never_appear_in_logs_or_the_server_database` greps the database,
   WAL and stderr for access and refresh tokens after a device revocation, and checks that
   audit rows carry only IDs. The disposable Secret Service test now proves the verified
   organisation ID and name are shown before saving, persisted in the profile row and never
   written as a secret. No environment-gated test hook exists in the production binary.

## Retests

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 373 distinct tests pass, 374 executions (269 unit, 14 auth,
  10 cli, 1 credential_store executed twice as parent and disposable child, 2
  journal_schema, 10 lifecycle, 12 server, 8 server_tenancy, 27 service, 13 session,
  7 tui), 0 failed.
- `python3 scripts/verify.py`: exit 0 (ledger check, skill drift, Python workflow and
  preview tests, formatting, strict Clippy, build, full tests and diff checks).
- `LIBSQLITE3_SYS_USE_PKG_CONFIG=1` strict cross-target Clippy with the Zig 0.13 wrappers:
  `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` both pass. These are static
  cross-checks only; no native Windows or macOS server run is claimed.
- The disposable Secret Service test ran natively on Linux and passed, including the
  verified organisation assertions.

## Residual risks and platform limits

- Linux is the only natively exercised server platform. Windows x64 and macOS ARM64 are
  static cross-target Clippy checks only; native server and credential-store acceptance
  remains F-065.
- Migration 003 deliberately drops every org-less F-019 credential. Clients must sign in
  once again; rollback requires restoring the pre-migration `server.sqlite3` and running
  the previous binary.
- Organisation rename/delete, invitations, team-open membership, profiles in the TUI,
  attribution capture and channel data routes are outside F-020 and are not claimed.
- Bootstrap creates an organisation only when absent and never renames one; a configured
  name change requires a separate operator action outside this story.
- Audit rows are content-free and contain no tokens, secrets or request bodies; they do
  carry account, device and organisation IDs, which are identity metadata rather than
  secrets.
- The writer queue remains bounded; a full queue is reported as a retryable 503
  `queue_full`, and `readyz` fails closed until migrations, bootstrap and the writer are up.

Verdict: clean
