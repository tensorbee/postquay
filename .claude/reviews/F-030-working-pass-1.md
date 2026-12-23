# F-030 working review, pass 1 (DeepSeek microscope)

Reviewed: the working tree on `sprint/s05` over `15bb817`, including all newly added files. Scope: the full F-030 diff against the approved plan, the S03/S04/S05 rulings and the acceptance entry, with attention to stale state, concurrent hydration, corrupt-file handling, the evidence gate and the server sweep.

## Acceptance trace

1. **Four states from hashed bytes, never from a body or path.** `src/attachments.rs` owns `VerificationState` and the short transitions; `src/messages.rs` projects `attachments: [{file_id, name, size_bytes, sha256, state, error?, offset?}]` from the journal row. `agent attachment MESSAGE_ID FILE_ID` re-hashes a verified local spool file and a verified remote cache file on the file pool before returning them; a changed or missing file is recorded `corrupt` and refused `attachment_not_verified`. Covered by `tests/attachments.rs` (real daemon, local), the service tests and the TUI assertion.
2. **Streaming hydration (S5-R3, S5-R8).** `RemoteApi::download_attachment` hands bounded 64 KiB chunks to the worker; the file pool appends 256 KiB cache chunks and re-hashes, never opening the journal. Worker tests prove bounded chunks, durable-offset resume, restart when a Range is ignored, quarantine on a digest mismatch and `Failed` after retries; a service test proves a remote hydration failure is recorded `download_failed` and answers `remote_unavailable`.
3. **Corrupt isolation and retry.** A mismatch renames the temp file into `cache/quarantine/` with a recorded error; a changed verified cache file is moved into quarantine before the row becomes `corrupt`, and a failed download removes its abandoned temp file. A retry replaces the previous corrupt record; restoring local bytes re-verifies. Interrupted hydrations reconcile to `remote` at start and stale temp files are removed.
4. **Evidence gate (S5-R5).** The client refuses `evidence_unverified` before any server call unless every reference is verified in its own journal: a remote row must be hydrated and hash-checked locally, and a local spool file is re-hashed on the file pool. The server validates inside the resolution transaction that each reference is a committed attachment in the same channel and thread and returns 400 `invalid_evidence` otherwise, writing no resolution row. Covered by the service tests (local and remote-origin evidence) and the real-server `tests/server_uploads.rs` test.
5. **Sweep (S5-R6).** One short IMMEDIATE transaction expires due reservations and selects stages and blobs; deletion and the content-free checkpoint run outside the writer on a blocking task. Expired stages are removed, active reservations survive, referenced blobs and recent complete uploads are kept, and an unexpired lease blocks blob reclamation while stage cleanup still runs; an expired lease lets reclamation resume. No migration: local schema 9 and server schema 7.
6. **CLI/TUI and errors.** `attachment` is a session action and an agent command; argument validation happens before dispatch; the TUI shows `[file ID] NAME (SIZE, STATE)` with a corrupt error and no download control. New codes map to the documented exit codes.

## Findings fixed in this pass

1. **Medium, abandoned cache temp files.** A failed or timed-out download left `cache/tmp/<nonce>` behind until the next service start, so repeated retries accumulated partial files. Every failure exit now removes its temp file on the file pool; the startup sweep still covers an interrupted process.
2. **Medium, changed verified cache file left in the valid path.** `agent attachment` on a verified remote row whose cache file changed recorded `corrupt` but left the bytes under `cache/attachments/`. It now moves the file into `cache/quarantine/` (or removes it if the move fails) before recording the state, so corrupt bytes are never in the valid cache path. Covered by a new file-pool test and a service test.
3. **Low, wrong recorded reason.** A size mismatch found while checking local evidence was recorded `digest_mismatch`; it now records `size_mismatch`, matching `agent attachment`.
4. **Low, verification-time boundary.** The recorded `evidence_verified_at` was read before hashing; it is now read after the last referenced file verifies, so the event payload's boundary is the completed hash.
5. **Low, ignored lease logging.** The design says an expired or malformed `maintenance/lease-<id>.json` is ignored and logged by ID only. Expired, unreadable, malformed and expiry-less leases now log only the lease ID; unexpired leases still block blob reclamation and log the same way.

## Known limits

- Remote hydration is covered by worker tests and service tests (failure, corrupt quarantine, verified reference, evidence gate) rather than a separate real-binary remote flow; `tests/attachments.rs` exercises the real daemon on a local channel.
- The full-disk case and the backup-lease producer belong to F-031/F-032. Native macOS and Windows acceptance remains F-065; both targets pass strict cross Clippy.

## Checks

- `python3 scripts/verify.py`: exit 0, 809 passed, 0 failed.
- `cargo fmt --check`: clean.
- Strict Clippy, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` with the Zig wrappers: pass.

Verdict: clean
