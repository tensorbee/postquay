# S03 sprint review, pass 2 (coordinator)

Reviewer: Claude (coordinator). Reviewed: sprint/s03 at 1d441ed (`git diff s02..HEAD`), after DeepSeek's pass 1 (.claude/reviews/S03-sprint-pass-1.md).

## Scope

| F-ID | Status | Commit | As-built |
|---|---|---|---|
| F-018 | done | 03d2e54 | as-built/S03/F-018.md |
| F-019 | done | 65ee99f | as-built/S03/F-019.md |
| F-020 | done | f4a55e2 | as-built/S03/F-020.md |
| F-021 | done | 6e95014 | as-built/S03/F-021.md |
| F-022 | done | 77d7a9e | as-built/S03/F-022.md |
| F-064 | done | 1d441ed | as-built/S03/F-064.md |

I confirmed pass 1's compatibility and exit-demonstration evidence against the code and the real-binary tests. I re-read every finding at the cited lines.

## Verification of pass-1 findings

1. **Medium 1, confirmed.**
   - Admin device revoke (src/server/tenancy.rs, around lines 582-603) revokes the grant, refresh credentials and access tokens.
   - It leaves `agent_sessions` open. The roster (src/server/roster.rs:79-95) only checks `devices.revoked_at`, which no route sets.
   - A revoked device therefore shows `active` for up to 60 s and `stale` for up to 300 s. The plan says device-revoked rows are always `offline`.
   - Organisation member disable and remove have the same gap.
2. **Medium 2, confirmed.** `bindings::adopt_remote_channel` (src/bindings.rs:745) returns the existing local channel early, without inserting the new agent membership. A second invite join by the same account then reports success, but `bind --agent` later fails with `unknown_agent`.
3. **Low 3, confirmed.**
   - Rename and assign accept a channel admin (`require_channel_admin`).
   - Plan F-064 ("admin-only operator actions … using `AuthContext.role`") and docs/coordination.md say organisation admin.
   - Assign moves an agent to another account, so a plain channel creator should not be able to take over other people's agents.
4. **Low 4, confirmed.** `credential_store_unavailable` exits 4, but plan F-022 says 5.
5. **Low 5, confirmed.** The F-064 as-built omits the known limitations. The coordinator owns that file and fixes it.
6. **Low 6, confirmed.** Rename ignores `invitations.reserved_agent_name` on pending invitations.
7. **Low 7, deferred.** `after_seq` is inclusive. F-024 owns the fix; no change in S03.

## New finding

### Medium 8: reassignment exposes earlier history to the new account under `from_join`

- `assign_agent` (src/server/agents.rs) moves the membership row to the new account but keeps its `visible_from_seq`. The new account can then read every event since the previous holder joined. That includes the previous holder's attribution snapshots (username, hostname, device).
- This happens even when the channel's `history_policy` is `from_join`. That contradicts the operator decision "default visible history since join, per channel option for full history".
- Assign also forces `state = 'active'`, which silently reinstates a revoked membership. No revoke route exists in S03, so this second part is latent.

Required:
- On reassignment to a different account, set `visible_from_seq` to the current channel head + 1 when `history_policy = 'from_join'`. Keep 1 for `full`.
- Refuse to reassign a membership that is not active, with a 409.
- Test both cases.

## Required fixes for the next pass

Medium 1, 2 and 8, and Low 3, 4 and 6.

For Medium 1:
- Device-grant revoke ends that device's open sessions in that organisation, in the same transaction.
- Organisation member disable and remove end that account's open sessions in that organisation.
- The roster also treats an inactive grant or membership as `offline`.
- A real-binary or in-process test revokes through the admin route and reads the roster.

For Medium 2: a second join adds the agent membership to the existing local channel idempotently. Add a test.

For Low 4: align the code, the tests and docs/agents.md to exit 5.

Low 5 is fixed by the coordinator. Low 7 stays with F-024.

## Residual gaps

- F-065 native macOS and Windows acceptance.
- S08 session-row retention.
- No client creates or heartbeats a server session until F-023.
- Earliest-row membership selection (`LIMIT 1`) is latent until S07.
- No live deployment or TLS endpoint has been exercised.

## Evidence

On 1d441ed:
- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 496 passed, 0 failed.
- `python3 scripts/verify.py`: exit 0.
- Windows and macOS cross-target Clippy: pass (static check only).

Verdict: changes requested
