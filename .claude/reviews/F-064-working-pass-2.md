# F-064 working review, pass 2 (coordinator)

Reviewer: Claude (coordinator). Reviewed: uncommitted working tree on sprint/s03 over 77d7a9e (DeepSeek pass 1), including the new src/server/{sessions,roster,agents}.rs, src/server/routes/sessions.rs, src/server/schema/005_attribution.sql, src/schema_004.sql and tests/attribution.rs.

## Scope

The F-064 acceptance text, the approved plan .claude/plans/F-064-design.md, ruling R12, and the full diff. I concentrated on the server session, rename and assign paths, the local identity snapshot, and the TUI roster.

## Sound

- Session create re-reads active channel membership for the caller's account, device ownership and an active `device_org_grants` row before inserting, and copies the device label into the session row. The schema 005 unique partial index enforces one open session per (channel, agent, device).
- Rename retires the old `channel_agent_names` row and inserts the new one in one immediate transaction, so the primary key enforces retired-name uniqueness.
- Rename and assign replay by `operation_id` with a digest check.
- Message attribution labels are capped at agent 32, username 32 and hostname 64.
- `postquay roster` fetches the remote roster on the profile worker, with the long client budget.

## Findings

### Medium 1: local identity snapshots record the real OS user and hostname

- `session::Identity::local` (src/session.rs) reads `USER`/`USERNAME` and `HOSTNAME`/`COMPUTERNAME` from the environment. Local sends copy those labels into the immutable message attribution columns, and they appear in context, inbox, thread and roster JSON.
- The plan says local-only channels use `account_id='local'`, `username='local'` and `hostname='unknown'`. It lists "OS hostname auto-detection beyond the suggested label" as outside this story. Because the snapshot is immutable, a real host name or user name written now can never be corrected.
- `local_identity_is_short_sanitised_and_deterministic` reads the real host environment in a test, which the plan forbids ("no real identity provider, keyring or hostname").

Required: local-only identity is `local`/`local`/`unknown` plus the deterministic local device ID, with no environment reads. Update the tests and docs to match.

### Medium 2: TUI roster rows for remote channels claim the local identity

- `snapshot::roster` always receives `Identity::local`. As a result, every local membership row of a profile-bound channel shows `account_id: "local"` with the OS user and host.
- That is a false attribution for a server channel. The plan requires identity to come only from verified rows, and never from the fetching client.

Required:
- Rows for a profile channel use that profile's verified account and device IDs (`Identity::remote`) and `unknown` labels until the server roster is cached.
- Rows for a profile channel are never labelled `local`.
- Add a TestBackend or snapshot unit test covering this.

### Low 3: reassignment can bind a membership to a device outside the organisation

In `assign_agent` (src/server/agents.rs):
- The target device is the newest unrevoked device of the account, with no check for an active `device_org_grants` row in this organisation.
- If the account has no device, `COALESCE` keeps the previous account's `device_id`, so the membership points to a device owned by someone else.

Required:
- Choose only a device with an active grant for this organisation and this account.
- If there is none, fail with a clear 409, or document and test a placeholder rule. The membership row must never reference another account's device.
- Add a unit test for both cases.

Note only, no change required: reassignment keeps the agent's channel role, so an agent that was channel admin hands admin to the new account. State this in docs/coordination.md § Joining and leaving.

## Evidence

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 488 test runs passed, 0 failed.
- `python3 scripts/verify.py`: exit 0.

Verdict: changes requested
