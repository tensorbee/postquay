# F-059 working review, pass 1

## Reviewed revision and scope

- Branch `sprint/s11`, uncommitted working tree (no story commit exists yet). Reviewed the full diff including new files: `build.rs`, `src/doctor.rs`, `tests/doctor.rs`, `tests/operational_drills.rs`; modified `README.md`, `docs/agents.md`, `docs/experience.md`, `docs/hld/16-development-backlog.md`, `docs/installation.md`, `src/cli.rs`, `src/journal.rs`, `src/main.rs`, `src/service.rs`, `tests/cli.rs`.
- `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` carry the coordinator's in-progress/deepseek edits and were not changed by this review.
- Acceptance scope: `postquay doctor` with content-free JSON and bundle output; a Linux drill with 25 remote channels across two profiles, two concurrent 150 MiB transfers, a channel stopped mid-upload, a login-expiry fixture, disk and spool limits and a measured backup recovery; no server or local migration; no environment-gated test hook in the production binary; no real host, credential store, share or network.
- Rulings applied: S11-R6 (disposable Secret Service under `dbus-run-session`, skip only when it cannot start, print `SKIPPED` and record pending), S11-R11 (stopped service is `ok`/exit 0 with informational detail; bundle is the JSON envelope only; latency and recovery are measurements), S11-R2 (server 015 and local 019 unchanged), R1 (no production test hook), and the redaction rule.

## Findings

1. **High, fixed: a later warning could downgrade an earlier failure inside one check.** `src/doctor.rs` `install_check` assigned `status`/`code` directly, so a missing release version (fail) followed by a missing PATH entry (warn) could report the check as `warn` and exit 0. `journal_check` had the same shape for an unsupported schema followed by a mode failure. Fixed by the `escalate` helper at `src/doctor.rs:547`, which only raises severity and keeps the first code at a given rank. Added `escalation_never_downgrades_a_failure` at `src/doctor.rs` unit tests.

2. **Medium, fixed: install/update metadata could copy arbitrary strings.** `read_install_record` and `read_update_record` copied `release_version`, `target`, `previous_release`, `phase` and `last_outcome` verbatim. A corrupt record containing a token or an injected newline would have reached stdout and the bundle. Fixed with bounded allowlists `version_value` (`src/doctor.rs:438`), `target_value` (`src/doctor.rs:454`) and `state_value` (`src/doctor.rs:470`); an invalid value is omitted or turns the check into `install_incomplete`/`install_invalid`. Added `metadata_words_refuse_tokens_and_arbitrary_text`.

3. **Medium, fixed: read-only journal diagnosis could report a false failure while the service writes.** `journal::diagnose` and `doctor::open_read_only` opened the journal without a busy timeout, so a short writer transaction could surface as `journal_error`/exit 4. Both now set a 5 s busy timeout (`src/journal.rs:184`, `src/doctor.rs:384`) before `query_only`. This preserves read-only behaviour and does not migrate.

4. **Medium, fixed: the local journal was created mode 0644.** SQLite's default mode left message content readable to the group/other until a later check. `Journal::open` now calls `secure_journal_file` (`src/journal.rs:233`) after opening; on Unix it sets 0600, uses `symlink_metadata` and only chmods a regular file, so a symlink target is never changed. The doctor reports a non-0600 file as `invalid_state_directory`/fail.

5. **High, fixed: a channel stopped mid-transfer could still publish through reconciliation.** The drill exposed a real defect: stopping a channel during a deferred upload removed the in-memory upload, but a queued row whose manifest had completed could be replayed by the background reconciliation pass, and `resume_uploads` could restart a stopped channel's upload after a daemon restart. Fixed with `channel_running` (`src/service.rs:17086`) requiring both `desired_state='running'` and `observed_state='running'`; `PendingUpload::poll` (`src/service.rs:3962`) drops the in-memory transfer without publishing and leaves the outbox row and durable `upload_progress`; `resume_uploads` (`src/service.rs:4671`) skips a stopped channel; `prepare_queue_entries` (`src/service.rs:18486`) never prepares a replay for a stopped channel; and `channel start` schedules a reconciliation pass (`src/service.rs:6702`) so a completed manifest publishes from the recorded offset. The `queue_environment` fixture now observes `running` rather than `connected`. The drill proves the stopped alpha upload never publishes before or after re-login, and the full bin suite stays green.

6. **Low, fixed: the drill launcher built a shell script by joining unquoted arguments.** `UploadLauncher::spawn` (`tests/operational_drills.rs:169`) now runs `"$0" "$@"; sleep 300` and passes the binary and arguments as positional parameters, so a checkout or target path containing spaces cannot break the test. This is test-only and does not change the product binary.

7. **Low, fixed: README omitted `signed_out` from the profile states.** `profiles_check` reports `signed_out` as a zero entry; `README.md:512` now lists it alongside `connected`, `offline`, `reauth_required`, `locked` and `logged_out`.

8. **Informational, accepted: `login` cannot report a refresh expiry.** The local journal stores a credential reference, not the server-side refresh expiry, and the doctor must not read the credential store. `login_check` therefore reports reauth-required and locked counts and states that refresh expiry is not recorded locally; a reauth-required profile is a warning. This is a deliberate, documented deviation from the plan's "earliest refresh expiry" wording and is reflected in `README.md`, `docs/installation.md`, `docs/agents.md` and the backlog evidence. No secret is read.

9. **Informational, accepted: an older-schema journal reports zero profile/channel counts.** When `diagnose` reports an unsupported schema, the doctor does not open the journal for counts; the journal check is a warning with `unsupported_schema` and the counts are zero. This is preferable to reading a schema this build does not understand, and the warning is visible. A newer or invalid schema is refused with exit 2 and never migrated.

10. **Informational, accepted: a skipped drill returns success to Cargo.** S11-R6 requires a `SKIPPED` message and a pending record, not a failed suite; the test prints `SKIPPED: no disposable Secret Service` and `the drill is recorded pending, never passed`. On this machine both `dbus-run-session` and `gnome-keyring-daemon` are present, so the drill ran and passed; the skip path is only for a machine where the disposable service cannot start.

11. **Informational, environment only: one full verify run hit a pre-existing readiness timeout.** The first `python3 scripts/verify.py` run failed six `tests/local_trim.rs` tests with `service did not become ready` at their 5 s deadline, immediately after the drill and cross-Clippy load. `cargo test --locked --test local_trim` then passed 6/6, and a full verify rerun passed every target. No F-059 code changed; this is an existing timing margin under load, not a regression in this story. Recorded for the integrator.

## Acceptance trace

- **Doctor surface and redaction.** `tests/doctor.rs` runs the real binary against disposable state: check list, JSON shape, exit 0/4/2/3 cases, `--require-service`, stopped-service informational result, 0600 bundle, bundle equals printed envelope, read-only proof (journal bytes, `user_version` and row counts unchanged, fresh home not created), older/newer schema without migration, and a marker sweep. The seeded markers cover body, subject, attachment name, launcher path, token, profile name, channel name, agent name, `CARGO_MANIFEST_DIR` and the disposable home; none appears in stdout, stderr or the bundle. `tests/cli.rs` covers exact spellings, repeated flags, operator refusal and exit mapping. `src/doctor.rs` unit tests cover the RFC3339 parser, report status/exit, escalation and metadata allowlists.
- **25 channels, two profiles, concurrent transfers.** `tests/operational_drills.rs` creates 13 alpha and 12 beta remote channels (unique `remote_channel_id` = 25), adds a second active member to the three transfer channels via invitation/join, waits for every channel to report `running`, starts two concurrent 150 MiB uploads through long-lived approved sessions, stops alpha-01 while both uploads are `uploading`, and measures service status, channel list and a live TUI first frame while beta transfers. The record shows `channels:25`, `profiles:2`, `samples:5`, `within_target:true`, `service_status:5 ms`, `channel_list:85 ms`, `tui_snapshot:122 ms`, and healthy channels keep serving. Beta publishes; alpha never does, before or after re-login.
- **Login expiry.** The stopped server database has alpha's `refresh_credentials.expires_at` and `access_tokens.revoked_at` set to 2020; alpha reads `reauth_required` while beta stays `connected` and every other beta channel stays `running`. `profile logout` plus re-login resumes only alpha's running channels; alpha-01 stays stopped and its upload never publishes. No content is written.
- **Disk and spool limits.** `serve --check-config` reports `disk_headroom` `ok`; the record carries the 70% alert and 85% refusal thresholds and `insufficient_storage`. Three sparse 200 MiB attachments exceed the 512 MiB message quota and are refused `attachment_quota_exceeded` (exit 2) before any copy; the 4 GiB scope constant is recorded.
- **Backup recovery.** `backup create` on the stopped synthetic server, removal of the data directory, `backup restore --no-independent-deletions` on the same config and restart record `recovery_ms:29154` against `backup_target_ms:60000`, `backup_within_target:true`. The drill itself finishes in 90–96 s, under 120 s.
- **No migration / no test hook.** `src/journal.rs` `SCHEMA_VERSION` remains 19 and no schema file changed; server schema 015 is untouched. `build.rs` emits only `POSTQUAY_TARGET`; no environment-gated branch exists in the production binary.

## Retests and evidence

- `cargo fmt --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — clean.
- `PATH=/tmp/opencode/zig-tools:$PATH CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — clean.
- `cargo test --locked --test doctor` — 7 passed, 0 failed.
- `cargo test --locked --test backup` — 7 passed, 0 failed.
- `cargo test --locked --test cli` — 31 passed, 0 failed.
- `cargo test --locked --bins` — 1098 passed, 0 failed.
- `cargo test --locked --test operational_drills -- --nocapture` — 1 passed, 0 failed, 90.39 s standalone; 95.75 s in the verify run. `drills.json` printed with `within_target:true`, `service_status:5`, `channel_list:85`, `tui_snapshot:122`, `backup_recovery_ms:29154`, `backup_within_target:true`.
- `python3 scripts/verify.py` — passed on rerun: ledger check, 22 skills in sync, 25 script tests, 12 Python preview tests (3 skipped by their own gates), fmt, Linux Clippy, build, full `cargo test --locked` (including the drill), and both `git diff --check` gates. The first run failed only the pre-existing `tests/local_trim.rs` 5 s readiness margin under load; that target passed 6/6 alone and in the rerun.
- No real Desktop/share, real keyring, real identity provider, real credential, network release host or paid coding host was contacted. The drill's server, issuer, homes, attachments and database are disposable synthetic fixtures.

## Platform limits

- Linux native is the only platform with drill and `doctor` end-to-end evidence. The drill is `#![cfg(target_os = "linux")]` and re-execs under `dbus-run-session`; it was not skipped on this machine.
- Windows x86_64-pc-windows-gnu and macOS aarch64-apple-darwin are strict cross-Clippy only. The Windows `GetDiskFreeSpaceExW` path and the macOS `statvfs` path compile but were not executed here; native macOS and Windows drill evidence is deferred to F-065 (S11-O1). The bundle symlink test is Unix-gated; the Windows path refuses a reparse point through `create_new` but has no native test in this story.
- `doctor` is read-only and never migrates; a WAL read may create a transient `-shm`, which is reported through `wal_present`.

Verdict: clean
