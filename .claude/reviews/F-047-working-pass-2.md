# F-047 working review, pass 2 (integrator microscope)

Reviewed the uncommitted F-047 tree against `.claude/plans/F-047-design.md` and S8-R1, R7, R8, R9, R11 and R12.

## Findings

1. **Medium: a crash after the blob rows commit leaves retired file bytes on disk forever (affects F-046 and F-047).**
   F-046's `reclaim_batch` and F-047's `reconcile_message_retired` (src/server/purge.rs) delete the `blobs` rows and expire the uploads (`blob_id = NULL`) in a transaction. Only after the commit do they remove `files/<channel>/<blob_id>`. If the process stops between the commit and the file removal, the next run finds no blob row:
   - the reclaim query joins `blobs`, so it selects nothing;
   - the restore re-application selects nothing either;
   - `uploads::sweep_plan` only considers files that still have a `blobs` row.

   The retired bytes then stay on disk with no row pointing at them. This breaks "without resurrecting deleted content" in a backup taken later, and breaks the honest bytes-reclaimed report.

   Fix it durably and idempotently. Either:
   - record the blob IDs pending file deletion before or in the same transaction as the row deletion, for example in the job checkpoint, or in a small content-free list for the restore path, then remove those files on resume or restart; or
   - add a bounded orphan sweep of `files/<channel>/` that removes only regular files whose name is a UUID with no `blobs` row. It must never touch stage or partial upload files, and must respect the maintenance lease rule (S5-R6).

   A test must stop between the commit and the file removal, for both the trim job and the restore path. It then proves the file is gone after the next run. No clock hooks.

2. **Medium: restore re-application fails when the restored database already has an active trim job for the channel.**
   `reconcile_message_retired` inserts a synthetic `trim_jobs` row with phase `retiring`. The unique index `trim_jobs_one_active` allows one non-terminal job per channel. A backup taken while a trim job was running restores with that job still active. The insert then fails, reconciliation returns `Internal`, and the server never becomes ready.

   Handle it explicitly without editing 014:
   - reuse the restored active job's scope only if that is safe;
   - otherwise mark the restored job `failed` with a content-free `error_class` such as `restore_superseded` before applying the record, and let the worker resume nothing for it.

   Document the choice, and test a restore whose backup holds a `retiring` job for the same channel.

## Checked and fine

- Local 14 rebuilds `held_drafts` with exactly the 011 shape plus `thread_retired`, recreates `held_drafts_by_channel`, and adds `channels.retirement_applied_revision`. There is no server migration.
- `sync::apply_retirements` clears subject, body and manifest, marks `server_retirement`, deletes the attachment rows, and deletes a cache file only when no other row references it. It holds queued, uncertain and held work in retired threads as `thread_retired`. It advances `retirement_applied_revision` only on a complete page. Placeholders are never overwritten. Purged channels keep their readable history, and local-only channels are untouched.
- The synthetic restore job populates `trim_items`, so the scoped triggers apply (S8-R7). A non-item message delete during a job is still refused (unit test). A restored revision is raised with `MAX`, never lowered.

Verdict: changes requested
