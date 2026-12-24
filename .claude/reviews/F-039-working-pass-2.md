# F-039 working review, pass 2 (Claude microscope)

Reviewed: the working tree on `sprint/s07` over `df7870b`, against `.claude/plans/F-039-design.md`, S7-R1, S7-R5, S7-R7, S7-R11, `docs/removal.md` and `docs/retention.md`, with DeepSeek's pass 1.

Confirmed sound: local schema 11 rebuild copies every `held_drafts` row and recreates the index; the pending gate is rechecked inside the `BEGIN IMMEDIATE` transaction; cache files are deleted only after the commit; a detached channel's local sessions stop validating because their binding row is gone; the replay barrier returns `channel_detached`; account leave derives the account from `AuthContext`, checks effects before any write (the promotion rolls back with the refusal), guards the last admin and never touches `device_org_grants`.

## Findings

1. **Medium — a sync or hydration result already in flight is applied after detach.** `apply_events_page` (src/service.rs) and `sync::ingest_events` / `sync::ingest_snapshot` have no detached guard, and neither does attachment hydration completion. A page or download the worker fetched before `channel detach --remove-cache` committed is applied afterwards: it re-inserts messages and inbox rows, advances the cursor that cache removal reset, and can write a verified file into `cache/attachments/` after the sweep. Without `--remove-cache` it still writes into a channel that is supposed to have stopped syncing. Fix: on the service thread, discard any events, snapshot, attachment-hydration or stream result for a channel whose `detached_at` is set (check inside the applying transaction, not only before it), delete any downloaded temp or cache file such a result produced, and leave the cursor untouched. Test it with a result delivered after detach, with and without `--remove-cache`.

2. **Medium — detach skips the server cleanup that `channel stop` does.** `channel_stop` queues `release_channel_leases` and `session_background` after replying, so the device's message claims and coordinator lease are released and its remote session ends. `channel_detach` deletes the bindings first, and `bindings::remote_session_target` needs a binding, so nothing is released: the server keeps the device's claims and coordinator lease until they lapse, their outside jobs then turn uncertain and hold the thread (F-033), and the remote session stays open until its TTL. Fix: resolve the remote session target before the detach transaction and, after replying, queue the same best-effort lease release and session end as `channel_stop`. Detach must still succeed with no network and never wait on it (an offline or signed-out profile simply skips the background step). Test: detaching a running channel whose agent holds a claim leads to its release on the server; detaching offline still succeeds immediately.

3. **Low — export does not carry attachment bytes, and the docs do not say so.** `--export DIR` writes the send fields and the staged manifest only; combined with `--discard-pending` the spool bytes are then deleted. That is a reasonable scope, but `docs/removal.md` and `channel detach --help` should state that export keeps the manifest, not the attachment content, so `--keep-held` is the choice that preserves files.

Retests to run after the fix: focused tests for 1 and 2, `python3 scripts/verify.py`, both strict cross Clippy targets.

Verdict: changes requested
