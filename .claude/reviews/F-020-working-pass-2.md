# F-020 working review, pass 2 (coordinator)

I reviewed DeepSeek's uncommitted F-020 diff over 19cd4e6 against the approved plan, rulings R4, R5 and R6, and pass 1. I read these:

- `src/server/schema/003_tenancy.sql`, `src/server/tenancy.rs` and `src/server/context.rs`
- `lookup_context`, `exchange` and `refresh` in `src/server/auth/tokens.rs`
- `src/server/routes/admin.rs` and `tests/server_tenancy.rs`

## Traced

- **Per-request checks:** every Tenant request goes through `lookup_context`, which joins the token to its device, organisation, membership and device grant. It refuses a revoked device or grant, an expired token, and a membership that is missing or inactive. Nothing is cached across requests.
- **Refresh:** refresh repeats the grant and membership checks, so it cannot mint a token for a revoked grant.
- **Exchange:** exchange pins exactly one organisation. With no eligible membership it returns `org_membership_required` (with issuer and subject); with several and no selection it returns `organisation_required`.
- **Admin mutations:** each runs in one `BEGIN IMMEDIATE` transaction and writes a content-free `org_audit` row.
- **Admin rechecks:** `require_admin_transaction` rechecks the caller inside the writer transaction, so a caller demoted mid-flight cannot mutate.
- **Last admin:** `guard_last_admin` counts active human administrators other than the target inside the same transaction. Workload admins do not count, and two concurrent demotions leave exactly one admin (unit and real-binary tests).
- **Cross-tenant scoping:** every admin query is scoped by `org_id = context.org.org_id`. The real-binary test shows cross-tenant PATCH, DELETE and device revoke return a 404 body identical to a random ID, and leave the target organisation's rows unchanged.
- **Forged fields:** `org_id`, `role` and `kind` in a request body are rejected.
- **Migration 003:** it drops every org-less credential, as ruled in R4, and the documentation says so.

## Finding

1. **Low, documentation; fixed by the coordinator in `docs/system.md`.** By the approved design, exchange reactivates a revoked `device_org_grants` row, and F-019 makes the client present its previous device. An administrator's device revocation therefore ends that device's credentials but does not stop the same account signing in again from it. I added a sentence: revocation is not a ban, and to keep a person out, disable or remove their membership. No code change.

## Coordinator retests (Linux)

- `cargo fmt --check` and strict Clippy: pass.
- `cargo test --locked`: 375 test runs, 0 failed. This includes 8 real-binary `server_tenancy` tests and the disposable Secret Service login, which shows the verified organisation.
- `.venv/bin/python scripts/verify.py`: exit 0.

Verdict: clean
