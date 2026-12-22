# S03 sprint review, pass 4 (coordinator)

Reviewer: Claude (coordinator). Reviewed: sprint/s03 at 1d441ed plus the uncommitted sprint fix diff from DeepSeek (.claude/reviews/S03-sprint-fix-pass-3.md), against the required items in .claude/reviews/S03-sprint-pass-2.md.

## Scope

All six S03 stories (F-018, F-019, F-020, F-021, F-022 and F-064) are done, with as-built entries. Pass 1's exit-demonstration and compatibility evidence still holds: the fix diff adds no migration and changes no wire format.

## Required items

- **Medium 1: fixed.**
  - Admin device-grant revoke sets `revoked_at` on that device's open `agent_sessions` in the organisation, in the same transaction.
  - Member disable and remove do the same for the account's open sessions.
  - The roster reads an inactive grant or membership as `offline`.
  - Tests: `revoking_a_device_grant_ends_its_open_sessions_in_that_organisation`, `disabling_or_removing_a_member_ends_its_open_sessions_in_that_organisation`, `an_inactive_grant_or_membership_reads_offline`, and the real-binary tests in tests/attribution.rs that revoke through the admin route.
- **Medium 2: fixed.**
  - `adopt_remote_channel` adds the agent membership to an existing local channel idempotently.
  - Channel listing counts distinct remote channel IDs, so one channel with two memberships is no longer reported as ambiguous.
  - Test: `a_second_join_adds_the_agent_to_the_existing_local_channel`.
- **Medium 8: fixed.**
  - Assign sets `visible_from_seq` to head + 1 under `from_join` and keeps 1 under `full`.
  - It refuses a non-active membership with 409 `membership_revoked`, and no longer forces `state = 'active'`.
  - Test: `assign_resets_visible_from_seq_and_refuses_an_inactive_membership`.
- **Low 3: fixed.** Rename and assign require the organisation admin role (`AuthContext.org.role`). Test: `a_channel_admin_who_is_not_an_organisation_admin_is_forbidden`.
- **Low 4: fixed.** `credential_store_unavailable` exits 5 in domain and CLI, with tests.
- **Low 5: fixed by the coordinator.** The F-064 as-built now has a Known limitations section.
- **Low 6: fixed.** Rename refuses a name reserved by a pending unexpired invitation with 409 `agent_name_conflict`. Test: `rename_refuses_a_name_reserved_by_a_pending_unexpired_invitation`.
- **Low 7: deferred to F-024 as planned.** `after_seq` is still inclusive.

No new findings.

## Evidence

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 505 test runs passed, 0 failed.
- `python3 scripts/verify.py`: exit 0.
- Strict Clippy for x86_64-pc-windows-gnu and aarch64-apple-darwin with the Zig wrappers: pass (static check only).

## Exit demonstration

- Two accounts on two registered devices join one private channel.
- The other organisation receives byte-identical 404s for the channel, roster, invitations and events, and no file endpoint exists.
- Evidence: the real-binary tests in tests/server_membership.rs and tests/attribution.rs, all passing in the run above. Pass 1 records the exact commands.

## Residual gaps

- F-065 native macOS and Windows acceptance.
- S08 session-row retention.
- No client creates or heartbeats a server session until F-023.
- `after_seq` inclusivity is owned by F-024.
- Earliest-row membership selection (`LIMIT 1`) is latent until S07.
- No live deployment or TLS endpoint has been exercised.

Verdict: clean
