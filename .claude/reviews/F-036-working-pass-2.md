# F-036 working review, pass 2 (Claude microscope)

Reviewed: the working tree on `sprint/s06` over `fd1c9b4` (20 tracked files plus `tests/server_transfers.rs`), against `.claude/plans/F-036-design.md`, S6-R1, R4, R8 and the F-033 effect rules.

Confirmed sound: `commit_transfer` re-checks every `proposal_items` revision and recorded holder and refuses with the stale item list; work and duty updates are revision-conditional; `handover_required` is enforced when work or duties move, with the override's `reconcile_required` as the only exception; every active claim in each moved thread is superseded with its unfinished effects promoted; `move_role` ends the old role lease and gives the successor a fresh lease only on the successor's own live session (no session or credential is carried over); authorship of existing messages is untouched; the proposal closes `committed` in the same transaction; one `work_transferred` event plus the role change event and receipts; a transfer receipt is written for each party account so either side can recover a lost response.

## Finding

1. **Medium: a job still in progress on the moved work does not block the transfer.** `uncertain_effect_for_work` looks only for `phase = 'uncertain'`. An `intent` or `started` effect under a live claim, or one left behind on an expired or released lease that no claim has yet promoted, passes the check; the commit then supersedes the claim, promotes the effect to `uncertain` and moves the work anyway. The successor inherits a thread whose external job may be running, which is what "until uncertain external effects are reconciled, keep affected work on hold" (docs/coordination.md step 6) and the F-036 acceptance ("no repeated external job") rule out at transfer time.
   Fix: before the uncertain check, promote abandoned `intent`/`started` effects in each moved thread whose lease is not active-and-unexpired (reuse or generalise `promote_abandoned_effects` from F-033 to the thread); then refuse the commit with 409 `effect_uncertain {effect_id, effect_ref}` when any effect in a moved thread is `uncertain` and unresolved, *or* still `intent`/`started` under a live claim. Nothing is written on refusal (the promotion of abandoned effects may commit only if you keep it in a separate write; simplest is to let the refusal roll it back, since the next claim re-promotes). Tests: a live claim with a `started` effect on a moved work item makes the completing accept 409 `effect_uncertain` and leaves holders, revisions and the claim unchanged; the same after the lease expires; after the effect is resolved the accept commits.

## Retests

Not rerun in this pass; DeepSeek reported 1020 passed, 0 failed, and clean native and cross Clippy.

Verdict: changes requested
