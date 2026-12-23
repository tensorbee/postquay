# S05 sprint review, pass 1 (DeepSeek)

Reviewed: `sprint/s05` at `505f470` (HEAD), the full diff `s04..HEAD` (`s04` = `9f156cd`), 106 files, +31,204/−2,206.

## Scope

| F-ID | Story | Status | As-built | Final story review |
|---|---|---|---|---|
| F-028 | Bounded file spool and manifests | done | `docs/sprints/as-built/S05/F-028.md` | `F-028-working-pass-4.md`, clean |
| F-029 | Resumable attachment transport | done | `docs/sprints/as-built/S05/F-029.md` | `F-029-working-pass-4.md`, clean |
| F-030 | Evidence inspection and recovery | done | `docs/sprints/as-built/S05/F-030.md` | `F-030-working-pass-4.md`, clean |
| F-031 | DigitalOcean deployment package | done | `docs/sprints/as-built/S05/F-031.md` | `F-031-working-pass-2.md`, clean |
| F-032 | Off-host backup and restore drill | done | `docs/sprints/as-built/S05/F-032.md` | `F-032-working-pass-4.md`, clean |

Every S05 story is done with an as-built file and a final clean working review. The ledger agrees (`sprint_workflow.py status`: F-028 to F-032 done; ready queue empty).

## Diff and compatibility

- **Server migrations.** Only `src/server/schema/007_uploads.sql` is added; `001_init.sql` to `006_messages.sql` are unchanged. `migrate::SCHEMA_VERSION` moves 6 → 7. `migrates_a_blank_database` applies 001–007 in order on a fresh database, `migrates_a_version_six_database_and_keeps_messages` upgrades a real version-6 database and keeps its rows; `a_failed_version_seven_migration_leaves_version_six_intact` and `refuses_an_incomplete_version_seven_schema` cover the failure and refusal paths. Readiness and `ROUTES.len()` are asserted as `schema_version: 7` and 39 routes.
- **Local migrations.** Only `src/schema_008.sql` and `src/schema_009.sql` are added; schemas 1–7 are unchanged. `journal::SCHEMA_VERSION` moves 7 → 9. `migrates_blank_database_and_reopens_twice` runs 1 → 9, `a_failed_version_eight_migration_leaves_version_seven_intact` covers 7 → 8 → 9, and `tests/journal_schema.rs` upgrades a real fixture to 9 and refuses newer, unversioned and incomplete journals. No migration was renumbered: 8 is F-028 (`spool_files`, `message_attachments`), 9 is F-029 (`upload_progress`, `download_offset`), and F-030, F-031 and F-032 add none, as S5-R7 requires.
- **IPC.** `PROTOCOL_VERSION` stays 1. New commands (`attachment`) and new JSON fields (`attachments`, `evidence`, `upload`, `download_offset`, backup reports) are additive; an older client still sends version 1 and an unknown command gets the versioned refusal. The outbox digest appends the manifest digest only when attachments exist, so an attachment-free S04 row keeps its exact digest and replays (covered by the S04-digest equality unit test and the resubmit test).
- **Exit codes.** The new codes are mapped and tested in `src/domain.rs`: `invalid_attachment_name`, `attachment_quota_exceeded`, `evidence_unverified`, `invalid_evidence`, `attachment_not_verified`, `request_too_large`, `upload_*` mismatches and the backup set refusals exit 2; `attachment_not_found` exits 3; `upload_expired`, `download_failed`, `insufficient_storage`, `backup_in_progress`, `backup_source_unavailable` and `encryptor_unavailable` exit 4; `upload_offset_mismatch` exits 6.
- **F-028/F-029 interaction.** No production path turns a local channel into a remote one: `channels.profile_id` is set at insert (or by test fixtures only); `channel list --all` adopts a remote membership as a new row with a new channel ID, and `UPDATE channels` only changes observed state and generation. A local spool copy therefore cannot silently become an upload. The spool copy is released only after `mark_accepted` on a `MessagePublished` outcome (`src/service.rs:2799`), and `message_attachments.spool_id ON DELETE RESTRICT` plus the sweep's `unreferenced_staged` query keep a local message's only copy.
- **F-029/F-030 interaction.** The sweep expires due `reserved`/`uploading` rows and reclaims complete-but-unpublished blobs in the same writer transaction that moves the owning upload to `expired` with `blob_id = NULL`. The client resets one entry once (`reset_expired`) and the whole manifest once after a publish 410 (`reset_publish_expired`); a second expiry fails the send. A held draft keeps its spool copy and `upload_progress`; a restart returns `hydrating` to `remote` and removes stale temp files.
- **F-030/F-027/F-026 interaction.** `evidence` is accepted only on `resolution`; the F-027 reply rules run before `validate_evidence`, so a non-requester still gets `not_requester`; the client gate checks its own journal and re-hashes a local spool file; the queued replay payload carries `evidence` and the server revalidates it inside the commit transaction.
- **F-030/F-032 interaction.** `sweep_plan` reads the lease decision before the plan and `apply_sweep` re-reads leases at the plan timestamp before unlinking; `backup create` writes its lease before the online snapshot, so a lease acquired after the plan is covered by the plan's committed upload state. Restore expires `reserved`/`uploading` uploads, ends sessions, applies revocations, removes stale leases and restores no `stage/` files. `referenced_blobs` includes blobs referenced by `uploads` as well as `message_attachments`, so a complete-but-unpublished upload's blob is copied and can be published after a restore.
- **F-031.** The Caddyfile streams (`flush_interval -1`, `read_timeout 0`, `write_timeout 0`, `dial_timeout 5s`), sets no body cap below 1 MiB, keeps WebSocket upgrade defaults, redacts the URI and auth/cookie headers, and writes 0600 logs. The firewall defaults to drop and limits SSH. Disk thresholds are 70% alert and 85% refusal. The server's own per-request timeout is the residual below.
- **Privacy and wording.** Logs contain counts, IDs, statuses and lease IDs only; the backup manifest carries counts and digests, not bodies, subjects or portable names; fixtures are synthetic. The backlog's F-032 line and `docs/digitalocean.md` now say "backup sets, optionally encrypted" (S5-O2).

## Exit demonstration

"Resume a 150 MiB transfer over a broken link, verify the bytes, and restore a synthetic project on a replacement host." Replayed with the existing real-binary tests read-only, on disposable loopback servers, synthetic OIDC fixtures (`tests/support/`), the dropping proxy and temporary state directories:

- `cargo test --locked --test server_uploads -- --nocapture` → `4 passed; 0 failed ... finished in 37.32s`. `a_150_mib_upload_resumes_over_a_broken_link_and_a_revoked_download_stops` generates a deterministic 150 MiB stream, starts a real `postquay serve` with a synthetic issuer, cuts the proxy at 70 MiB (`proxy.upload_bytes_forwarded() == 70 MiB`), asserts the durable offset is exactly 70 MiB, resumes to 150 MiB, completes, publishes, downloads and matches size and SHA-256, then revokes the device mid-download, asserts the stream stops within the 16 MiB/30 s recheck (≤20 MiB more) and a fresh request is 401/404.
- `cargo test --locked --test backup -- --nocapture` → `5 passed; 0 failed ... finished in 0.65s`. `restore_an_interrupted_pilot_on_a_fresh_host` runs the real `postquay backup create` against a live synthetic server (schema 7, app version 0.1.0, plaintext, counts 1/1/1/1), confirms the live database is unchanged, restores into a fresh temporary data directory as the replacement host, starts `serve` there, verifies the message and attachment bytes and digest, the revoked device (401), the disabled membership (403), ended sessions, expired interrupted uploads with an empty `stage/`, two applied revocations, and a measured `recovery_ms`; the source server keeps serving.
- `cargo test --locked --test attachments -- --nocapture` → `5 passed; 0 failed ... finished in 33.17s` (local send/reply, refusals, interrupted-staging sweep, a 256 MiB copy that does not block `status`/`inbox`/a second send, evidence gating).
- `cargo test --locked --test deploy -- --nocapture` → `13 passed; 0 failed ... finished in 0.00s` (templates, unit, firewall, scripts, runbook, rendered `--check-config`).
- `python3 -m unittest tests.test_deploy -v` → `Ran 7 tests ... OK (skipped=2)`; `caddy` and `shellcheck` are not installed here, so the static directive checks stood in.

Per operator decision S5-O1 the live DigitalOcean pilot (TLS chain, private listeners, restart, WebSocket reconnect) and the live off-host restore onto a replacement Droplet are operator-run runbook steps with `deploy/pilot-check.sh`; they were not run here and are recorded as external gaps, not defects. The replacement host in the automated drill is a fresh temporary data directory, as S5-O1 requires.

## Checks I ran

- `cargo fmt --check` → exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` → exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` → exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` → exit 0.
- `cargo test --locked` → exit 0.
- `python3 scripts/verify.py` → exit 0, `880 passed; 0 failed` across 32 test binaries; Python `scripts` 10 tests OK, Python `tests` 12 ran OK (3 skipped); `git diff --check` and `git diff --cached --check` pass.

## Issues

### High

1. **The streaming download is bounded by the 30 s JSON HTTP timeout, so a 150 MiB attachment cannot be hydrated on a normal pilot link.** `src/client/http.rs:14` sets `HTTP_TIMEOUT = 30s`; `agent()` (`src/client/http.rs:49-57`) applies it as ureq's overall request deadline, including body reads; `bearer_download` (`src/client/http.rs:617-658`) uses that agent and maps any read error to `ClientError::InvalidResponse` (`:642-643`); `download_attachment` (`src/workers.rs:2688-2694`) treats `InvalidResponse` as `download_failed`, removes the temp file and marks the row `corrupt`. Concrete failure: a 150 MiB attachment at 20 Mbit/s (2.5 MB/s) needs about 63 s; the ureq deadline fires at 30 s, the read returns a timeout, the worker removes the partial temp file and records `download_failed`; no `Range` resume happens, and a retry starts from zero, so the same file never hydrates on that link. The 150 MiB test passes only because loopback finishes well under 30 s, and the worker tests use a fake `RemoteApi`. Fix direction: use an agent with no overall deadline (or a per-read timeout) for `bearer_download`, treat a read timeout as `ServiceUnavailable` so the existing Range resume and three-attempt loop apply, and add a slow-link acceptance test; record the limit in the as-built if it is retained.

### Medium

2. **The server's 10 s route timeout bounds each 1 MiB upload chunk, and a 408 is a terminal client failure.** `src/server/http.rs:32` (`REQUEST_TIMEOUT = 10s`) and `:370-373` apply the timeout to every route, including `PATCH /v1/uploads/{upload_id}`. A 1 MiB chunk on a link slower than about 0.84 Mbit/s takes more than 10 s; `tower-http` answers 408 with an empty body, `upload_chunk` maps it through `remote_failure` (`src/workers.rs:2457`, `:1726-1739`) to `InvalidResponse`, and `handle_failure` (`src/service.rs:2903-2909`) fails the send terminally and releases the spool copy instead of resuming. The same 10 s timeout covers `POST .../complete`, whose 150 MiB hash runs before the response (`src/server/routes/uploads.rs:288-348`); a slow disk can fail the publish terminally. Fix direction: exempt the chunk and completion routes from the 10 s route timeout (or raise it above a chunk's worst case), and map 408 to a retryable `ServiceUnavailable` so the client resumes from the durable offset.

### Low

3. **`unreferenced_staged` does not consider `upload_progress.spool_id`.** `src/spool.rs:263-290` keeps a staged spool row only when a `message_attachments`, outbox or held-draft reference exists. Current paths (accept, discard, fail, resubmit) preserve the invariant, but a future path that deletes an outbox or held row without clearing progress could let the startup sweep delete a spool file still named by `upload_progress` (the FK cascade would then drop the progress row). Adding `upload_progress` to the reference query is cheap defence in depth.

4. **`agent attachment` uses the 80 s CLI budget against a 600 s hydration deadline.** `src/service.rs:3658` allows a hydration 600 s, while `client_read_timeout("attachment")` (`src/service.rs:1382-1404`) is 80 s. A slow but progressing hydration returns retryable `remote_unavailable` at 80 s while the daemon continues; a later `agent attachment` reports `hydrating` progress. This is documented as a retried remote read, but the 600 s/80 s mismatch is not called out; either shorten the daemon deadline or state the relationship.

5. **A PATCH against an already-complete upload returns `upload_not_complete`.** `src/server/routes/uploads.rs:140-142` returns 409 `upload_not_complete` when `state == "complete"`, which is a misleading code for a duplicate final chunk and maps to exit 2. The client never sends that PATCH in the normal flow (a duplicate chunk at the same offset is `upload_offset_mismatch`, which it repairs through the status route), so this is a nit rather than a demonstrated failure.

## Residual gaps (accepted)

- **F-065:** native macOS and Windows acceptance for the file pool, portable-name folding, long paths, cache and backup/restore remains pending; only cross-target Clippy was run here.
- **S5-O1:** the live DigitalOcean pilot (TLS chain, private listeners, restart, WebSocket reconnect) and the live off-host restore onto a replacement Droplet were not run; they are operator-run with `deploy/pilot-check.sh` and recorded as external gaps, not defects. The full-disk guard is also an operator step.
- **S07:** `deletions.jsonl` is empty and versioned (`deletions_available: false`) until S07; restore refuses a missing revocation log but accepts the empty deletion log with that label, so the operator must reapply independent deletion records before serving a restored backup.
- **S08:** retention and local spool/cache eviction rules are documented but not implemented; a local spool file remains the only copy until then.
- **`messages (channel_id, thread_id)` index:** loading a thread still needs an index, which requires a server migration; this is the same gap S04 recorded.
- **Local tooling:** `caddy`, `shellcheck` and a real `age` are not installed here; the deploy tests fell back to static checks and the encrypted-set test used a synthetic external tool. The changed-original `attachment_changed` case is covered through injected `FileOps`, not the real daemon, because the production binary has no test hook.
- **Client transport limits:** the High and Medium items above are code limits, not accepted residual gaps; the as-built files should record them until fixed.

Verdict: changes requested
