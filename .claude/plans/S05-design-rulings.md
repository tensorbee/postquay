# S05 design rulings (coordinator, 2026-12-22)

Binding for F-028 to F-032. These rulings settle the open decisions in the DeepSeek plans `.claude/plans/F-028-design.md` to `F-032-design.md`. Every S03 and S04 ruling still applies: R1 (no environment test hooks), S4-R7 (no encryption of message bodies at rest), and the single-writer and worker-I/O invariants.

## Accepted as recommended

| Story | Accepted decisions |
|---|---|
| F-028 | 1, 2, 3, 4, 5 |
| F-029 | 1 (PATCH), 3, 4, 6, 7; decisions 2 and 5 are replaced by S5-R1 and S5-R2 |
| F-030 | 2, 4, 5, 6; decisions 1 and 3 are refined by S5-R5 |
| F-031 | 1 to 5 |
| F-032 | 1 to 7, subject to S5-R6 and S5-R7 |

## Operator decisions (2026-12-22)

**S5-O1. The pilot host is a runbook only.**
- S05 builds the deployment package, local validation and a local simulated restore drill on a fresh temporary data directory.
- The live Droplet checks become an operator runbook plus a script that the operator runs: TLS, private listeners, restart, WebSocket reconnect, and a restore onto a replacement host.
- Automated tests never provision or contact a paid host.
- The sprint review records the live pilot as an external gap, not a defect.

**S5-O2. Backup encryption is optional and off by default.**
- A backup set is plaintext by default.
- An optional `--encrypt-to RECIPIENT` step, using an injected external tool such as age, runs only when configured. No key material is kept in the repository.
- Correct the "encrypted backup sets" wording in docs/hld/16-development-backlog.md § F-032 and in docs/digitalocean.md § Backup and restore runbook to "backup sets, optionally encrypted".

## Rulings

**S5-R1. Chunk size and the upload route body limit (F-029).**
- Upload chunks are 1 MiB. `PATCH /v1/uploads/{id}` has its own body limit of 1 MiB and streams the body to the stage file.
- The 128 KiB JSON request cap and the 64 KiB JSON response cap stay unchanged for every JSON route.
- Reason: 64 KiB chunks make about 2,400 writer transactions and round trips for 150 MiB. 1 MiB chunks keep the writer and the network efficient.
- The client may send a smaller final chunk.
- A chunk over 1 MiB is refused with 413.

**S5-R2. An attachment send is a two-phase operation (F-029, with F-026).**
- **Consent:** attaching files is consent for the transfer to run past the command. The bytes are not visible to anyone until the publish commits.
- **Command result:** a remote send with attachments commits its outbox row and returns `state: "uploading"` with exit 0, the `operation_id`, `message_id` and `upload: {offset, size}`. It does not wait for the 80 s deferred budget.
- **Resume and publish:** the daemon resumes the upload after a broken link or a restart while the profile is signed in, and publishes as soon as every entry completes. The 24-hour `expires_at` from F-026 applies.
- **Offline at send time:** with `allow_queue = false` and a profile already known to be offline, the send is refused before any copy, with `remote_unavailable`, as in F-026.
- **Barriers:** the F-026 barriers (S4-R3) apply before every chunk and before the publish. A barred row moves to `held_drafts` together with its spool references.
- **Settling:** `agent receipt` reports `uploading` with its progress, then the settled state.
- **Docs:** describe this in docs/agents.md and docs/system.md.

**S5-R3. File copy and hashing never run on the service thread (F-028, F-029, F-030).**
- Snapshotting a source file into the spool, hashing a spool file for upload, and verifying a downloaded file all run on a dedicated file thread or bounded pool, which never opens the journal.
- The service thread performs only the short journal transactions: quota reservation, the staged and verified transitions, and the outbox commit.
- `agent send --attach` therefore becomes a deferred command. Add it to `client_read_timeout`.
- Concurrent sends must not block other IPC requests while a 256 MiB copy runs. Add a test for this.
- The F-029 cache writer is this same file thread.

**S5-R4. Lifetime of spool copies (F-028, F-029; retention and removal).**
- **Remote channels:**
  - a spool file is kept while its outbox row is `queued`, `uploading` or `uncertain`, or is held in `held_drafts`;
  - it is deleted when the publish is accepted (the server blob is then the copy), when it is discarded, or when it fails or expires;
  - this mirrors the F-026 payload lifetime.
- **Local channels:** the spool file is the only copy of the attachment and is kept with the message. S08 retention and channel removal must cover it.
- **Docs:** update docs/retention.md and docs/removal.md. Test the deletion on accept and on discard.

**S5-R5. What counts as verified evidence for a resolution (F-030).**
- "Requires evidence" means an explicit `evidence: [{message_id, file_id}]` list on `resolve` (F-030 decision 1).
- **Client check:** the resolving client refuses with 409 `evidence_unverified` unless every listed attachment is `verified` **in its own journal**:
  - for a remote attachment, it was hydrated and the hash was checked locally;
  - for a local attachment, the spool file was re-hashed.
- **Server check:** the server additionally validates that each reference is in the same channel and thread, and that the attachment row is committed. It returns 400 `invalid_evidence` otherwise.
- Reason: the requester resolves after verification (docs/system.md § Agent handling). Every published remote attachment is committed by construction, so a check on the server alone would never refuse anything.
- **Acceptance test:** a corrupt or unhydrated attachment blocks the resolution, and a verified one allows it.

**S5-R6. Maintenance leases expire (F-030, F-032).**
- A file lease `maintenance/lease-<id>.json` records its owner process, its creation time and an `expires_at` of at most 6 hours. The backup renews it while running.
- The sweep ignores an expired lease, and logs the lease ID only.
- Lease files are created 0600 under the owner-only data directory.
- `backup create` runs as a separate process against the live server. It uses the SQLite online backup API through a read connection and never writes to the live database.
- Test that a crashed backup's stale lease stops blocking reclamation after it expires.

**S5-R7. Migration numbers.** These are fixed and must not be renumbered.

| Schema | Owner | Contents |
|---|---|---|
| Local 8 | F-028 | `spool_files`, `message_attachments` with the verification-state columns |
| Server 007 | F-029 | `uploads`, `blobs`, `message_attachments` |
| Local 9 | F-029 | `upload_progress`, plus any download-progress columns |

F-030, F-031 and F-032 add no migration.

**S5-R8. Download streams recheck authorisation (F-029).**
- A download stream rechecks the token, device grant and membership at least every 16 MiB or 30 s, whichever comes first. A failed recheck ends the stream.
- An upload rechecks on every chunk.
- Test that a revocation during an open 150 MiB download stops it.
