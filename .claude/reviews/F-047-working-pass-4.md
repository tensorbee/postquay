# F-047 working review, pass 4 (integrator final)

Checked DeepSeek's pass-3 fixes against `.claude/reviews/F-047-working-pass-2.md`.

1. Crash-safe reclamation:
   - The trim job (`reclaim_batch`, then `trim_files_done`) now removes the file before the `blobs` row is deleted, so the row stays the durable record until the file is gone.
   - The restore path (`reconcile_message_retired`) follows the same order. Its synthetic restore job stays in place until every file is removed.
   - Between the file removal and the row deletion, the upload stays `complete`. A new publish cannot use it there, because upload rows are bound to the retired message ID, and that ID cannot be reused (`thread_retired` / `operation_conflict`).
   - A maintenance lease hands the blob to the F-030 sweep, and the row is kept.
   - Unit tests cover a crash between the steps on both paths. Fixed.
2. A restored active job: `supersede_restored_active_job` marks a restored operator or policy job `failed` with `restore_superseded` and deletes a leftover restore job. The worker never resumes a superseded job. This is tested. Fixed.

Integrator checks: `python3 scripts/verify.py` exit 0 (1306 passed, 0 failed); Windows and macOS strict cross-Clippy exit 0; no shipped or committed migration edited.

Verdict: clean
