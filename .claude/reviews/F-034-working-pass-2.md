# F-034 working review, pass 2 (Claude microscope)

Reviewed: the working tree on `sprint/s06` over `70bc83f` (F-034 diff plus the new files `src/server/coordination.rs`, `src/server/routes/coordination.rs`, `src/server/schema/009_coordination.sql`, `tests/coordination.rs`, `tests/server_coordination.rs`), against `.claude/plans/F-034-design.md` and S6-R1, R3, R6, R7.

Confirmed sound: one coordinator row per channel created with the channel and backfilled at revision 0; the revision advances on request, release and grant and not on policy; `self_request = 0` refuses before any write; one `coordinator_changed` event and one receipt per active member in the same transaction; acknowledgement never touches `channel_coordinators`, so a delayed stand-down cannot remove a newer holder; grant and policy are the only admin-gated actions and the coordinator gets no admin right; delivery marking reads first and writes nothing on an empty set; the read view carries no `effect_ref`; session end, device and account revocation and agent reassignment end the role lease; local channels fail closed.

## Findings

1. **Medium: coordinator fencing is computed from `MAX(fencing)`.** `src/server/coordination.rs` `next_fencing` reads `COALESCE(MAX(fencing), 0) FROM coordinator_leases`. If S08 retention or any later cleanup removes old lease rows, a fencing number can be reused, which is the exact defect the F-033 design rules out for claims. Fix: keep the last coordinator fencing durably, for example a `lease_fencing INTEGER NOT NULL DEFAULT 0 CHECK(lease_fencing >= 0)` column on `channel_coordinators` in schema 009 (not yet committed, so edit 009 in place), incremented in the same transaction as each lease insert; backfill 0. Test: delete the old lease rows after a release, acquire again, and assert the fencing is still higher than every earlier one.

2. **Low: a heartbeat revives an expired role lease.** `extend_lease_for_session` updates any `state = 'active'` lease for the session, including one already past `expires_at`, so a lease the read view reported as gone comes back without a new fencing. Fix: extend only when `expires_at > now`; an expired active lease is ended (`state = 'ended'`) instead, and the holder re-acquires through `POST .../coordination/lease` with a new fencing. Test: let the lease pass `last_seen + 300 s`, send a heartbeat, and assert the old lease is ended and a fresh acquire returns a higher fencing.

## Retests

Not rerun in this pass; pass 1 reported 962 passed, 0 failed, with clean native and cross Clippy.

Verdict: changes requested
