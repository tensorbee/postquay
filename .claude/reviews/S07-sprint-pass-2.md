# S07 sprint review, pass 2 (integrator)

Scope: sprint/s07 from s06 to HEAD (F-039 to F-043, all done with as-built evidence) plus the uncommitted DeepSeek fix pass 1 (`.claude/reviews/S07-sprint-fixes-1.md`).

## Pass 1 findings

All four pass 1 findings were confirmed in the code before the fix pass and are fixed:
- High 1, the F-035 override cycle: `revoke_all` nulls `transfer_proposals.override_id`, `override_audit.proposal_id` and `transition_previews.proposal_id` before the delete loop. 010 and 012 have no update trigger on those tables. Both the purge job and `reconcile_deletion` call it. Tests in tests/server_purge.rs drive a real override and a pre-purge restore with `--deletions`.
- Medium 2: the recorded requester and second approver keep job and lifecycle status, only while they are active organisation members, and only for a `purging` or deleted channel. Others still get the uniform 404.
- Low 3: `--keep-held` with `--discard-pending` is refused `invalid_request` (exit 2) in the CLI, the service and `bindings::detach`, before any write.
- Low 4: the last-admin guard and transfer target require an active human `org_memberships` row.

## Independent checks

- Tombstones (`channel_tombstones`, 012) and `DeletionRecord` (src/backup.rs:141) carry IDs, generation, timestamps, outcome and audit reference only: no name, subject, body or path.
- Every lifecycle mutation route (preview, archive, restore, purge, purge approve) calls `require_recent_sign_in` (src/server/lifecycle.rs:451, 718, 875; src/server/purge.rs:334, 464).
- No migration added in the fix pass; shipped migrations unchanged.

## Issues

### Medium 1. A device that saw a purge can never adopt a new channel that reuses the name

`bindings::apply_purged` (src/bindings.rs:744) keeps the local channel row with its `name`, as designed (history stays readable, nothing is deleted automatically). The local unique index `channels_scoped_name ON channels(COALESCE(profile_id,'local'), name)` (src/schema_003.sql:20) then keeps the name taken in that profile, and there is no local command that removes a channel row. Adopting the new remote channel (src/bindings.rs:1414-1430) inserts a row with the same name and is refused `channel_exists`.

Failure scenario: the S07 exit flow continued one step. The desk creates a new `pilot` (new ID, as the F-042 reused-names rule requires); the laptop that saw the purge runs `channel bind ... pilot`, and the bind fails with `channel_exists` forever. The only way out is a new profile. The F-042 plan says "the client resolves by immutable ID, never by name, so nothing crosses the boundary", but the local name index makes the name cross it. tests/exit_s07.rs never binds the new channel on the laptop.

Fix without a migration (S7-R1): in the same `apply_purged` transaction, free the name. For example, rename the row to a deterministic name that cannot collide with a valid remote name and still identifies it, such as `<name>~purged-<id8>`, checking the local name rules and the scoped index. Keep history readable under it, keep `observed_state='purged'`, and document it in docs/removal.md. Any equivalent that frees the name and keeps the history is acceptable. Tests: a service test that a purged channel row no longer blocks a same-name adopt; extend tests/exit_s07.rs so the returning laptop binds the new `pilot` and gets the new channel ID, its old local history stays readable under the renamed row, and nothing from the old channel appears in the new one.

## Verification

DeepSeek fix pass 1 reported `python3 scripts/verify.py` exit 0 with 1206 passed and 0 failed, and both cross-Clippy targets passing; I will re-run both after fix pass 2.

Residual gaps: F-065 native macOS and Windows; S5-O1 live pilot and off-host restore; S08 retention; the messages (channel_id, thread_id) index; stale_generation drafts discard-only.

Verdict: changes requested
