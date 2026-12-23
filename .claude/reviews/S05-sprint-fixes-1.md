# S05 sprint review fix pass 1 (DeepSeek, owner `deepseek`)

Reviewed the working tree on `sprint/s05` against `505f470` (the commit reviewed by
`.claude/reviews/S05-sprint-pass-2.md`). This pass fixes pass 2 findings 1–5 only;
pass 2 overrides pass 1 where the two differ. No migration was added (S5-R7:
server schema stays 7, local schema stays 9). No client sync logic was changed for
finding 5.

Changed files:

- `src/client/http.rs` — finding 1, finding 2 (client side)
- `src/server/http.rs` — finding 2 (server side)
- `src/workers.rs` — finding 2 (408/502/503/504 mapping)
- `src/service.rs` — finding 2 (service resume test) and finding 4 (hydration progress test)
- `src/spool.rs` — finding 3
- `src/backup.rs` — finding 5 (restore report field)
- `tests/backup.rs` — finding 5 (report assertion)
- `src/cli.rs`, `README.md`, `docs/agents.md`, `docs/system.md` — finding 4 docs
- `deploy/README.md`, `docs/digitalocean.md` — finding 5 docs
- `docs/hld/16-development-backlog.md` — finding 5 F-042 acceptance line

## Scope

Pass 2 findings:

1. **High.** The 30 s overall ureq deadline covered a streaming attachment body,
   and a body read error mapped to `InvalidResponse`/`download_failed` instead of a
   resumable break.
2. **Medium.** The server's global 10 s route timeout covered the 1 MiB chunk and
   the completion hash, and the client treated 408/502/503/504 as terminal.
3. **Low.** `unreferenced_staged` did not consider `upload_progress.spool_id`.
4. **Low.** The 600 s daemon hydration deadline and the 80 s CLI budget were not
   documented, and no test asserted that a later call reports progress instead of
   starting a new download.
5. **Medium.** A restore with a data gap leaves existing devices ahead of the
   restored server; docs, a restore-report head summary and an F-042 acceptance
   line were required, with no client sync change.

Pass 1's low nit (a duplicate PATCH against an already-complete upload returns
`upload_not_complete`) is not part of pass 2's findings and was left unchanged.

## Findings, fixes and tests

### 1. Streaming download no longer bounded by the 30 s JSON deadline

`src/client/http.rs`:

- Added `streaming_agent()`/`streaming_agent_with_idle()`: no overall request
  deadline, 30 s connect timeout, 30 s per-read/write idle timeout, redirects 0.
- `bearer_download` uses that agent through `bearer_download_with`; a body read
  I/O error or idle timeout maps to `ClientError::ServiceUnavailable`, so the
  existing worker `Range` resume and three-attempt budget apply from the durable
  `download_offset`. A body above `MAX_ATTACHMENT_BYTES` still maps to
  `InvalidResponse`.

Tests:

- `a_download_cut_mid_body_is_retryable_and_resumes_with_range`: a loopback stub
  sends the first half of a body with a full `Content-Length`, closes the socket,
  then answers the second request with 206 and `Content-Range`; the first call is
  `ServiceUnavailable`, the second sends `Range: bytes=<cut>-` and the accumulated
  bytes and SHA-256 match the payload.
- `a_download_idle_timeout_is_retryable`: a stub sends headers and stalls; a
  200 ms idle-timeout agent returns `ServiceUnavailable`.

The existing worker test `a_download_resumes_from_the_durable_offset_after_a_broken_link`
still proves the worker-level Range resume and final verification.

### 2. Sized server route timeouts and retryable proxy/route timeouts

`src/server/http.rs`:

- Added `CHUNK_REQUEST_TIMEOUT = 120 s` and `COMPLETION_REQUEST_TIMEOUT = 600 s`.
- Added `route_timeout(route)`: chunk 120 s, completion 600 s, every other route
  the existing 10 s `REQUEST_TIMEOUT`.
- The router now applies the timeout per route (outermost layer, so it covers body
  reads and the completion hash) instead of a single global 10 s layer.

`src/client/http.rs`:

- `bearer_patch_bytes` uses the idle-timeout streaming agent, so a chunk request
  has no overall deadline shorter than the server's 120 s chunk route.
- `complete_upload` uses the same streaming agent through `bearer_post_with`, so a
  256 MiB completion is not cut at 30 s.

`src/workers.rs`:

- `upload_chunk` and `complete_upload` map 408, 502, 503 and 504 to
  `WorkerFailure::Unavailable`. `handle_failure` resumes through the status route
  and the durable server offset instead of failing the send and releasing the
  spool copy. 413, 409, 410 and 404 keep their documented mappings.

Tests:

- `upload_transfer_routes_have_sized_timeouts_and_every_other_route_keeps_ten_seconds`
  asserts 120 s and 600 s for the two routes and 10 s for every other route, with
  exactly two sized routes.
- `a_chunk_or_completion_timeout_is_a_retryable_transport_failure` loops over 408,
  502, 503 and 504 for both chunk and completion and asserts `Unavailable` and a
  successful retry.
- `a_chunk_and_completion_timeout_resume_from_the_durable_offset_and_publish`
  drives the real `PendingUpload` state machine against a synthetic server that
  answers one chunk and one completion with 408; it asserts no re-reservation, the
  durable offset equals the file size, the completion is retried once, the outbox
  is `accepted`, progress/spool rows are cleared and the spool file is released.

### 3. `unreferenced_staged` includes `upload_progress.spool_id`

`src/spool.rs` adds
`NOT EXISTS (SELECT 1 FROM upload_progress up WHERE up.spool_id = s.spool_id)` to
the sweep query.

Test: `an_upload_progress_reference_keeps_its_staged_row` stages a spool row with
an `uploading` progress row, asserts the sweep keeps it, deletes the progress row,
then asserts the next sweep reclaims the row and file.

### 4. Hydration budget relationship documented and tested

- `src/cli.rs` `--help`: `agent attachment` now states that a hydration outliving
  the 80 s budget returns retryable `remote_unavailable` and continues in the
  daemon, and a later call reports `hydrating` progress or the verified path.
- `README.md` (deferred-budget paragraph and F-030 paragraph), `docs/agents.md`
  and `docs/system.md` state the 80 s CLI / 600 s daemon relationship, the
  retryable `remote_unavailable`, and the later `hydrating` progress or verified
  path.

Test: `a_second_attachment_call_while_hydrating_reports_progress_not_a_new_download`
sets a remote row to `hydrating` with `download_offset = 42` (the state left by a
client timeout while the daemon continues), calls `agent attachment` twice, and
asserts both calls succeed with `state: "hydrating"`, `offset: 42`, no `path`, and
that the row is still `hydrating`. The synthetic remote has no download route, so
a new download would have answered `remote_unavailable`; the success envelopes
therefore prove no second download started.

### 5. Restore data gap, report heads and F-042 acceptance

- `deploy/README.md` step 8 and `docs/digitalocean.md` step 4 now state plainly
  that after a restore with a data gap every existing device is ahead of the
  restored server, why new messages are skipped, and the operator procedure:
  fence the old instance, record the restored per-channel heads from the restore
  report, compare each device's cursor, and have every device re-enrol with a
  fresh journal profile before use.
- `src/backup.rs` adds `ChannelHead { channel_id, head_seq }` and
  `RestoreReport.channel_heads`, read from `channels` after the restore
  transaction and serialized as `channel_heads` (IDs and head sequence only, no
  names).
- `docs/hld/16-development-backlog.md` § F-042 now carries the required acceptance
  line: "A device whose cursor is ahead of a restored server detects the
  regression, quarantines its unacknowledged operations and rebuilds without
  skipping new messages."
- No client sync code (`src/sync.rs`) was changed.

Tests:

- `restore_applies_revocations_ends_sessions_and_expires_uploads` now gives the
  fixture channel a committed head of 1 and asserts the typed report and JSON
  `channel_heads` contain `{channel_id, head_seq: 1}` with no `name`.
- `tests/backup.rs::restore_an_interrupted_pilot_on_a_fresh_host` asserts the real
  `postquay backup restore` report carries one head per restored channel, includes
  the pilot channel with a head sequence, and exposes IDs only.

## Microscope review notes

- **Stale state.** The download path keeps partial bytes and resumes from the
  durable offset; a timed-out chunk is resolved by `GET /v1/uploads/{id}` before
  retrying; a hydrating row reports its persisted `download_offset`; the sweep
  keeps a spool row while any `upload_progress` row names it.
- **Concurrent writes.** The server chunk route still serialises per-upload work
  under the upload lock; the route timeout changes do not alter that lock. The
  restore head query runs after the single restore transaction commits.
- **Failed operations.** 413/409/410/404 upload mappings are unchanged. A read
  error on a download is retryable, while an over-limit body remains
  `InvalidResponse`. A restore head-read failure maps to `restore_failed` before
  the temporary tree is renamed, so the target stays untouched.
- **Crash recovery.** No schema or durable-format change. The worker still resumes
  uploads from the server offset and downloads from `download_offset`; the
  restore report is derived from the restored database.
- **Redaction.** No new logs or payload fields carry content. The restore report
  carries channel IDs and heads only; the hydration envelope carries IDs, state
  and offset.
- **Unsupported platforms.** The ureq agent, `Duration` constants, tower-http
  layers, SQLite query and report field are portable; no platform-gated tests were
  added. Cross-target Clippy passed for Windows GNU and macOS ARM64.

## Retests and evidence

Focused tests (all passed):

- `cargo test --locked a_download_cut_mid_body_is_retryable_and_resumes_with_range`
- `cargo test --locked a_download_idle_timeout_is_retryable`
- `cargo test --locked --bin postquay upload_transfer_routes_have_sized_timeouts_and_every_other_route_keeps_ten_seconds`
- `cargo test --locked --bin postquay a_chunk_or_completion_timeout_is_a_retryable_transport_failure`
- `cargo test --locked --bin postquay a_chunk_and_completion_timeout_resume_from_the_durable_offset_and_publish`
- `cargo test --locked --bin postquay an_upload_progress_reference_keeps_its_staged_row`
- `cargo test --locked --bin postquay a_second_attachment_call_while_hydrating_reports_progress_not_a_new_download`
- `cargo test --locked --bin postquay restore_applies_revocations_ends_sessions_and_expires_uploads`
- `cargo test --locked --test backup` → 5 passed, 0 failed
- `cargo test --locked --test server_uploads` → 4 passed, 0 failed (37.16 s)
- `cargo test --locked --test attachments` → 5 passed, 0 failed (33.02 s)

Final checks:

- `cargo fmt --check` → exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` → exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` → exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` → exit 0.
- `python3 scripts/verify.py` → exit 0; `cargo test --locked` 698 unit tests and 181 integration tests, 0 failed; Python `scripts` 10 tests OK; Python `tests` 12 ran OK (3 skipped); `git diff --check` and `git diff --cached --check` clean.

## Platform limits

- Linux is exercised natively by the focused unit tests and the real-binary
  `tests/backup`, `tests/server_uploads` and `tests/attachments` suites.
- macOS ARM64 and Windows x64 are cross-compiled and Clippy-checked with the
  provided toolchains; native macOS/Windows acceptance remains F-065.
- The live DigitalOcean pilot and live off-host restore remain operator-run
  (S5-O1) and are not claimed here.
- No environment-gated test hooks were added to the production binary (R1).

Verdict: clean
