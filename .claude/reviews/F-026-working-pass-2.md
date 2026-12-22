# F-026 working review, pass 2 (Claude microscope)

Scope: DeepSeek pass 1. The diff has 21 files: 3,647 lines added and 118 removed. It adds `src/schema_007.sql` and `tests/queue.rs`. I read the outbox and held-draft code in `src/messages.rs`, background reconciliation and resubmit in `src/service.rs`, and `queue_reconcile` in `src/workers.rs`.

## Findings

### High 1: background replay skips the S4-R3 barriers

`background_queue_reconcile` (src/service.rs) sends every `queued` and `uncertain` row from `messages::reconciliation_entries` straight to the worker. It never calls `messages::barrier_for`. `queue_reconcile` in the worker then replays consented rows on a receipt 404.

S4-R4 says: "404 with `allow_queue = 1` → replay with the same operation ID, after the barriers". docs/removal.md step 8 says a returning device checks membership and generation **before** replaying work.

Today the background pass replays a row even when the journal has already recorded one of these:
- a logout;
- a `device_revoked` or `grant_revoked` error;
- `membership_revoked` on the channel;
- a newer channel generation.

Only the server's refusal stops it. The resubmit command checks the barriers; the background pass does not.

Required fix:
- In `background_queue_reconcile`, evaluate `barrier_for` for each entry before building the worker job, in the service thread.
- A consented row with a barrier moves to `held_drafts` with that reason, in one transaction, and is not sent.
- A non-consented row with a barrier is still reconciled by the receipt lookup only. It must never be replayed.
- Easiest: add a `receipt_only` or `replay_allowed` flag to `QueueReconcileEntry`, and let the worker's 404 branch respect it. A barred non-consented row then keeps the same path, 404 → `not_committed`, without a replay.
- **Test:** one service-level test per barrier (logout, `device_revoked`, `membership_revoked` and `stale_generation`). In each, the barred consented row is held, the injected remote sees **zero** publish calls, and receipt lookups are allowed.

### Medium 2: replay can send default content when the payload is missing or unreadable

`queue_requests` (src/service.rs) falls back to `json!({})` when `payload` is NULL or does not parse. It then builds a `PublishRequest` with kind "question" and an empty subject and body.

Today only rows from before schema 7 have a NULL payload, and they have `allow_queue = 0`. They are never replayed, but only by coincidence. A consented row with a damaged payload would publish an empty, wrongly typed message under the original `message_id` and `operation_id`. That message is then permanent and immutable.

Required fix:
- A row whose payload is missing or does not parse into the required fields is never replayable. Mark it receipt-only.
- If its receipt is missing, move it to `failed` with result `payload_unavailable`, or hold it. Never send defaults.
- **Test:** a consented row with a NULL payload and one with a broken payload. Each makes zero publish calls and ends in that documented state.

### Medium 3: the stored payload outlives delivery

`outbox.payload` keeps the full subject and body. `mark_accepted` never clears it, so every remote send keeps a second plaintext copy in `outbox` for good. That includes plain sends without queue consent, because `stage_remote` always writes the payload. Retention trim and channel removal know about `messages`, but not this copy.

Required fix:
- Set `payload = NULL` in `mark_accepted`, and wherever a row reaches `accepted` through reconciliation or `accept_held`.
- Also clear it when the row is discarded, and when it reaches a final `failed` state that cannot be resubmitted.
- Keep the payload only while the row is `queued`, `uncertain`, or `failed` and still resubmittable, and in `held_drafts`.
- A repeated `stage_remote` on an accepted row already returns the recorded result. Confirm that it does not need the payload: digest equality is enough.
- docs/retention.md and docs/removal.md: state that the outbox and held-draft payloads exist only until the row settles or is discarded, and that channel removal deletes them.
- **Test:** after an accepted send and after a discard, the outbox payload is NULL.

### Low 4: a failed hold is swallowed

In the `Resubmit` branches, `let _ = messages::hold_draft(...)` ignores a journal failure. The command then returns the barrier error while the row stays in the outbox. Propagate the error instead, as `journal_error`.

## Checks I re-ran

None yet. I will rerun verify and cross Clippy once these are fixed.

Verdict: changes requested
