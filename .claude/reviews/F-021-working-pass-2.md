# F-021 working review, pass 2 (coordinator)

I reviewed DeepSeek's uncommitted F-021 diff over f4a55e2 against the approved plan, ruling R7 and pass 1. I read these:

- `src/server/schema/004_membership.sql`
- `create_invitation`, `preview`, `redeem`, `join_channel`, the read paths and the access helpers in `src/server/membership.rs`
- `src/server/routes/invitations.rs`, the route table, and the `docs/retention.md` change

## Traced

- **Org scoping:** every channel and invitation path resolves the channel or invite against `context.org.org_id` before any membership or admin check, so cross-tenant IDs are the uniform 404. `require_channel_admin` lets an org admin through, but every caller resolves the channel inside the organisation first. The plan allows org admins to invite.
- **Redeem:** it runs in one `BEGIN IMMEDIATE` and sweeps expired pending invites first (R7). It compares the SHA-256 hex in constant time. It refuses the wrong account without consuming the invite, marks the invite consumed conditionally on `state = 'pending'`, and appends `member_joined` with the attribution snapshot. A replay by the consuming account returns the same membership.
- **Secret handling:** the invite secret travels only in the JSON body, never in a path or query, so route-template logging cannot capture it. Only its hash is stored.
- **Name races:** duplicate names are settled by the `channel_agent_names` primary key, which includes retired names, plus the partial unique pending-reservation index.
- **History visibility:** `visible_from_seq` is 1 for `full` and the join event's own sequence for `from_join`. Event reads apply `seq >= max(after_seq, visible_from_seq)`.
- **Retention docs:** the `docs/retention.md` edit only clarifies that `visible_from_seq` is a read boundary, not a trim. I checked it against the retention rules, and nothing is deleted.

## Notes (no change in F-021)

1. **For F-024:** `GET /events?after_seq=N` is inclusive (`seq >= N`), as the plan specifies. The cursor work in F-024 should either rename the parameter or make it exclusive, so a client resuming from its last seen sequence does not receive that event again.
2. **Edge case:** `channel_membership` takes the earliest membership row for an account. An account that holds two agents in one channel (one by invite, one by create), where the earlier one is revoked, would be refused reads. Revocation and leaving are later stories, which must pick the active row.

## Coordinator retests (Linux)

- `cargo fmt --check` and strict Clippy: pass.
- `cargo test --locked`: 414 test runs, 0 failed. This includes 8 real-binary `server_membership` tests covering:
  - wrong account, expiry, two redemptions and duplicate-name races;
  - team-open join, operation-id replay and conflict;
  - restart survival, secret redaction, and the R11 exit scenario with cross-tenant 404s.
- `.venv/bin/python scripts/verify.py`: exit 0.
- Cross-target strict Clippy with `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`, using the Zig `cc` wrappers in `/tmp/opencode/zig-tools` (`CC_aarch64_apple_darwin` set for macOS): `x86_64-pc-windows-gnu` exit 0 and `aarch64-apple-darwin` exit 0. Pass 1 reported these as unavailable; this run supplies the static evidence.

Verdict: clean
