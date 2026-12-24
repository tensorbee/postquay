# S08 design rulings (coordinator)

These rulings bind F-044 to F-048. Where a ruling and a plan differ, the ruling wins. Prior rulings S3 to S7 stay binding.

## Migration ownership

- **S8-R1.** Each story owns these migrations, and no other story adds one:
  - F-044: server 013;
  - F-045: local 13;
  - F-046: server 014;
  - F-047: local 14;
  - F-048: server 015 and local 15.

  Server 016 and local 16 stay unused. Shipped migrations stay byte-identical; triggers and tables are changed only by recreating them in the owning migration.

## Accepted recommendations

- **S8-R2.** DeepSeek's consolidated open decisions 1 to 29 are accepted as recommended, except where S8-R3 to S8-R12 change them. In particular:
  - the preview stores a digest and counts and F-046 recomputes (1);
  - the retained floor stays dormant and events are kept (2);
  - `--profile` plus a channel name or ID (3);
  - pinned and disputed reasons are reserved at 0 (4);
  - duties are channel-level (5);
  - terminal proposals are eligible (6);
  - local scope on a local channel is refused `unsupported` (7);
  - local apply needs no phrase (8);
  - retrieval uses a `thread_id` filter on the events route (9);
  - local handover evidence is excluded conservatively (10);
  - attachment-only eviction resets the row to `remote` (11);
  - eviction keeps placeholder rows (12);
  - one retirement record per message (13);
  - the seven job phases (14);
  - `thread_retired` is exit 2 (15);
  - one revision bump per job (16);
  - purge removes the trim tables (17);
  - blob files are deferred under a backup lease (18);
  - a member retirement feed (19);
  - a synthetic restore job (20);
  - feed timing (21);
  - an applied-revision cursor (22);
  - policy tables (23);
  - `daily`/`weekly`/`off` (25);
  - one run for missed slots (26);
  - system-issued policy runs (27);
  - `Z` for the History screen (28);
  - an on-demand estimate (29).

## Changed decisions

- **S8-R3. Phrases name the immutable ID (decision 24 and F-046).** Every server phrase carries the first eight characters of the channel UUID, as the S07 lifecycle phrases do:
  - `TRIM <name> <id8> <count>`;
  - `POLICY <name> <id8> <min_age_days>` for grant and update;
  - `POLICY <name> <id8> REVOKE`.

  Each is compared exactly on the server.
- **S8-R4. Human administrators only.** docs/retention.md says an "online human channel administrator". A server preview, a trim request, a cancellation and a policy grant, update or revoke require an account with an active `org_memberships` row in the channel's organisation and `kind='human'`. It must also be a channel admin or organisation admin, with a recent sign-in (S7-R3). A workload account is refused `operator_forbidden` (exit 5).

  A policy run re-checks its grantor the same way at every run. If the grantor no longer qualifies, the policy pauses with `pause_reason='operator_revoked'` and no job is created. A running `source='operator'` job fails with `operator_revoked`, as planned.
- **S8-R5. Cutoff uses server time.** Eligibility compares the server-assigned commit time of each message, which is `messages.created_at` on the server, and the local copy of that server value on the client. A client-supplied time never counts. The implementer confirms in F-044 which column holds the server value on both sides and records it.
- **S8-R6. Every reference to a retired row is handled explicitly (S07 sprint-review lesson).** Before writing 014, enumerate with `PRAGMA foreign_key_list` every table whose foreign keys reference `messages`, `message_attachments` or `blobs`. The known ones are:
  - 006, at lines 38, 39 and 64;
  - 007, at lines 41, 75 and 76;
  - 008, at lines 36, 60, 72 and 93.

  Then check 009 to 013 as well. For each referencing table, the plan records one of three treatments:
  - (a) rebuilt in 014 without that foreign key, because the row is content-free and must survive (receipts, fencing counters);
  - (b) deleted for the retired thread in a stated FK-safe order;
  - (c) a reference that can never point at an eligible thread, with the reason.

  Also check for cycles, such as the F-035 override cycle, and break them as `revoke_all` does. A test seeds every referencing row type for an eligible resolved thread, including a terminal proposal, an override, a handover citation, a completed claim and effect, and an attachment. The test then proves the job completes with zero live rows. Rebuilt tables keep their columns, keys, indexes, triggers and rows exactly, and the migration test compares row counts.
- **S8-R7. Delete triggers are scoped to the job's own rows.** The recreated 014 delete triggers permit deletion while the channel is `purging`, as in 012, or in two narrow cases:
  - a `messages` or `message_attachments` row whose `thread_id` is a `pending` or `retired` item of a trim job for that channel in `retiring`;
  - a `blobs` row while a trim job for that channel is in `reclaiming` and no `message_attachments` row references the blob.

  An active job alone never unlocks deletion of the whole channel. The F-047 synthetic restore job must populate `trim_items` so it passes the same scoped triggers. A test proves that deleting a non-item message during a job still raises the immutable error.
- **S8-R8. Pages and snapshots after retirement.** After a retirement, an events page or snapshot that would reference a retired message carries a content-free marker, such as `retired:true` with IDs only. It never carries an error, and it never silently drops the sequence. Old and new clients must ingest such a page without failing and without re-requesting the body. Normal ingestion never overwrites a local placeholder row; only an explicit `history retrieve` rehydrates one.
- **S8-R9. Server retirement clears connected copies (F-047).** A device that applies a retirement clears the cached body, subject and attachments of each retired message, as F-047 designs. This follows docs/retention.md ("Reconcile every connected copy"). It is deliberately different from S7-R7, where a confirmed purge leaves local history readable for inspection.

  F-047's sentence "There is no automatic local deletion of history on a purge or retirement" contradicts this and is struck. The docs must state both rules side by side. Local-only channels are never affected.
- **S8-R10. Cancellation scope.** `POST /v1/admin/jobs/{job_id}/cancel` cancels trim jobs only. A purge job answers `job_not_cancellable` (exit 2), and the purge path is unchanged.
- **S8-R11. Tests move time without hooks.** As S7-R11:
  - unit tests use `FixedClock`;
  - integration tests pass an explicit `--before` instant or edit a stopped server's SQLite fixture, for example to move `created_at`, `next_due_at` or `expires_at`.

  No production clock override, environment variable or hidden flag is added.
- **S8-R12. Agents are excluded.** Every `history` command and route is refused inside an agent session with `operator_forbidden` (exit 5), including preview, apply, retrieve, status, cancel and policy. The agent API gains nothing in S08.

## Delivery

Serial: F-044, F-045, F-046, F-047, F-048. F-048 owns the exit demonstration `tests/exit_s08.rs`. Each story follows the S07 pattern:
1. DeepSeek implementation pass 1, with its own working review.
2. Integrator microscope, pass 2.
3. A DeepSeek fix pass if needed.
4. Final integrator check.
5. Verify and both cross-Clippy targets.
6. As-built note, `complete`, and commit.
