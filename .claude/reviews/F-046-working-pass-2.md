# F-046 working review, pass 2 (integrator microscope)

Reviewed the uncommitted F-046 tree against `.claude/plans/F-046-design.md` and S8-R1, R3, R4, R6, R7, R8, R10, R11 and R12.

## Findings

1. **Medium: a retired marker for a message the device never had becomes a live blank message (S8-R8).**
   The server's `retired_message` sends `retired:true` with empty subject and body. Client `src/sync.rs` parses `retired`, but `insert_message` then stores the marker as an ordinary row with `evicted_at IS NULL`. The inbox shows an empty live message, and `history retrieve` reports it `already_present`. When a retired marker's message is absent locally, insert it as a content-free placeholder: `evicted_at` set, `eviction_reason = 'server_retirement'`, the value local 13 reserved. Never overwrite an existing row, and never store attachment rows for it. Clearing an existing full local copy stays F-047's job. Add a sync test where a device with no copy ingests a retired marker. It gets a placeholder, the cursor advances, and retrieval answers `content_unavailable`.

2. **Medium: retirement rows carry the revision before the job, not the revision the job publishes.**
   `retire_thread` writes `message_retirements.retention_revision = job.retention_revision`. Completion then publishes `job.retention_revision + 1`. F-047's `GET /v1/channels/{id}/retirements?after_revision=N` must return the retirements a device at revision N has not applied. With the current value, a device at revision N would miss the job that moved the channel from N to N+1. Record the revision the job will publish (`job.retention_revision + 1`) and test that the rows carry it. Also state the meaning in the 014 header, as a comment only. 014 is not shipped yet, so editing it is allowed, but keep the table shape.

3. **Process: do not write `docs/sprints/as-built/`.**
   The prompt said not to touch it, and pass 1 created `docs/sprints/as-built/S08/F-046.md`. Leave it as it is now: the integrator replaces it.

## Checked and fine

- `PRAGMA foreign_key_list` on a database built from 001 to 014 shows the only references to `messages`, `message_attachments` and `blobs`: self references, `uploads`, `message_attachments`, `work_assignments`, `claims` and `claim_effects`. Each is covered by treatment (a), (b) or (c). `message_receipts` and `claim_fencing_counters` are rebuilt without the foreign key, and the row-count test is present.
- The delete triggers are scoped to `retiring` items, and to unreferenced blobs in `reclaiming`. `reclaim_batch` deletes only blobs whose upload belongs to a retired message, and `uploads` rows are never deleted.
- `trim_request` checks the human admin, recent sign-in, the actor-bound one-use preview, generation, revision, digest recompute and the exact phrase. Each running batch re-checks the channel phase and the operator, and re-evaluates each thread.
- Cancel is trim-only, and a purge job answers `job_not_cancellable`.
- No clock hooks were added, and no shipped migration was edited.

Verdict: changes requested
