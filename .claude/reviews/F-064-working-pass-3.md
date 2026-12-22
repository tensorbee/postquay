# F-064 working review, pass 3 (implementer)

Reviewer: DeepSeek (owner `deepseek`). Reviewed: the uncommitted working tree on `sprint/s03` over `77d7a9e`, including every new file from passes 1 and 2 and the fix-pass-3 changes. This pass fixes the coordinator pass-2 findings and re-reviews the full story diff.

## Reviewed revision and file list

Working tree on `sprint/s03`, baseline `77d7a9e`, no commits made by this pass.

Story files (modified or new):

- New: `src/server/schema/005_attribution.sql`, `src/server/sessions.rs`, `src/server/roster.rs`, `src/server/agents.rs`, `src/server/routes/sessions.rs`, `src/schema_004.sql`, `tests/attribution.rs`.
- Modified server: `src/server/mod.rs`, `db.rs`, `migrate.rs`, `error.rs`, `http.rs`, `membership.rs`, `routes/mod.rs`, `routes/channels.rs`, `routes/org.rs`.
- Modified client/journal: `src/journal.rs`, `src/messages.rs`, `src/bindings.rs`, `src/session.rs`, `src/snapshot.rs`, `src/tui.rs`, `src/ui.rs`, `src/domain.rs`, `src/cli.rs`, `src/service.rs`, `src/workers.rs`, `src/client/http.rs`, `src/client/mod.rs`.
- Tests: `tests/attribution.rs`, `tests/session.rs`, `tests/service.rs`, `tests/server.rs`, `tests/server_membership.rs`, `tests/journal_schema.rs`, `tests/auth.rs`, `tests/support/server.rs`.
- Docs: `README.md`, `docs/system.md`, `docs/experience.md`, `docs/agents.md`, `docs/digitalocean.md`, `docs/coordination.md`, `docs/removal.md`.

## Scope

The F-064 acceptance text, the approved plan `.claude/plans/F-064-design.md`, ruling R12 and the S03 rulings R1-R12, with concentration on the pass-2 findings: local identity, the TUI/snapshot roster identity for profile channels, and reassignment device selection. Also traced every acceptance clause through code and tests: two people on one host, one person on two hosts, two devices with the same hostname, identity surviving rename/reassignment, caller identity rejection, masked labels, offline state, control-character handling, cross-tenant isolation, and local schema 4.

## Issues found and fixed

### Pass-2 Medium 1: local identity recorded the real OS user and hostname

- `session::Identity::local` no longer reads `USER`, `USERNAME`, `HOSTNAME` or `COMPUTERNAME`. It returns the fixed `account_id='local'`, `username='local'`, `hostname='unknown'` and the deterministic UUID-shaped local device ID derived from the canonical state directory.
- `src/session.rs` unit test `local_identity_is_local_and_unknown_without_host_reads` asserts the exact fixed values, determinism and that different state directories get different device IDs; `remote_identity_labels_stay_unknown_until_verified` covers the remote path. No test reads the host environment.
- End-to-end evidence: `tests/session.rs` now asserts `context`, inbox and thread JSON carry `local`/`local`/`unknown`, the deterministic device ID and the grant session ID, with the legacy `sender` retained.
- Removed the now-unused `short_label`/`is_bidi_control` helpers from `src/session.rs`; server and TUI sanitisation remain in `src/server/sessions.rs` and `src/tui.rs`.
- Cross-cutting test hygiene: `client::suggested_hostname` was split into the pure `hostname_label(raw)` and the production `os_hostname()` call, so `suggests_a_short_control_free_hostname` no longer reads the real host. Production behaviour is unchanged (the F-019 suggested label is still the short OS hostname, which the plan keeps outside F-064).

### Pass-2 Medium 2: snapshot/TUI roster rows for profile channels claimed the local identity

- `snapshot::snapshot` now selects `profiles.account_id` and `profiles.device_id` per channel and builds the roster identity per channel: local-only channels use `Identity::local`, profile channels use `Identity::remote` with `unknown` username/hostname.
- Profile roster rows are labelled `kind="unknown"`, never `local`; status is `unknown` while the profile is online (no server roster fetched yet) and `offline` when disconnected or signed out.
- Found and fixed a related stale-state bug: the roster status match compared the connection label against `"connected"`, but `profiles::connection_label` returns `"online"`, so a connected profile could never read `unknown`. It now matches `"online"`.
- New snapshot unit tests: `local_channel_roster_is_local_and_never_reads_the_host` and `profile_channel_roster_uses_the_profile_identity_never_local`.
- New TUI TestBackend test `roster_keeps_two_devices_with_the_same_hostname_separate` proves two sessions of one agent on one hostname stay as two rows with distinct suffixes.

### Pass-2 Low 3: reassignment could bind a membership to another account's device

- `assign` now selects only an unrevoked device (`devices.revoked_at IS NULL`) whose `device_org_grants` row is `state='active'`, `revoked_at IS NULL`, for the caller's organisation and the target account. When none exists it fails whole with 409 `no_eligible_device` before any write.
- The membership update sets `device_id = ?` to that device (no `COALESCE` fallback to the previous account's device), and a row-count check fails the transaction with `internal_error` if the single membership row is missing, so the agent row and membership can never disagree.
- Added `AuthError::NoEligibleDevice` (409, code `no_eligible_device`, fixed description with no labels), mapped in `domain::ErrorBody::invite_error`, `ErrorBody::exit_code` and `cli::service_exit_code` to exit 2, with unit tests. Also preserved `session_closed` (5), `agent_name_conflict` and `name_retired` (2) through `invite_error` instead of collapsing to `remote_error`.
- Unit test `assign_requires_a_device_with_an_active_grant_in_this_org` covers: no grant, a grant in another organisation, a revoked grant, nothing written on failure, and a successful transfer to the target account's own device (with an owner check).
- Integration test `assign_requires_an_active_device_grant_for_the_target_account` pre-provisions an account with no device (409), then signs it in and confirms the assign succeeds and the roster shows the new account and device.
- Documented the rule and the role carry-over in `docs/coordination.md` § Joining and leaving, plus `docs/system.md`, `docs/agents.md`, `docs/digitalocean.md`, `README.md` and `postquay --help`: reassignment keeps the agent's channel role, so a channel-admin agent hands channel admin to the new account; organisation roles never change.

### Other findings fixed in this pass

- Masked-label evidence: new real-binary test `labels_appear_only_in_authorised_json_not_in_server_logs` asserts the roster JSON carries the synthetic username and hostname while the captured server stderr contains none of the username, hostname, tool label or agent name.
- Stale documentation: `README.md` and `docs/system.md`/`docs/digitalocean.md` now state readiness `schema_version: 5`, `user_version` 5 and include `agent_sessions` and the new tenant routes.
- Local identity documentation was corrected everywhere from the plan's earlier "short OS user/hostname" wording to the coordinator-required `local`/`local`/`unknown` fixed identity.

## Retests

- `cargo test --locked` after the fixes: 496 passed, 0 failed across 16 test targets (374 unit tests; `attribution` 7, `auth` 14, `cli` 10, `credential_store` 1+1, `journal_schema` 2, `lifecycle` 10, `profiles` 1+1, `server` 12, `server_membership` 8, `server_tenancy` 8, `service` 27, `session` 13, `tui` 7).
- Focused reruns: `local_identity_is_local_and_unknown_without_host_reads`, `remote_identity_labels_stay_unknown_until_verified`, `local_channel_roster_is_local_and_never_reads_the_host`, `profile_channel_roster_uses_the_profile_identity_never_local`, `assign_requires_a_device_with_an_active_grant_in_this_org`, `assign_requires_an_active_device_grant_for_the_target_account`, `two_sessions_in_one_checkout_stay_isolated`, `raw_ipc_requires_a_session_and_rejects_overrides`, `roster_keeps_two_devices_with_the_same_hostname_separate`, `labels_appear_only_in_authorised_json_not_in_server_logs`, `identity_and_operation_errors_keep_documented_exit_codes`, `maps_documented_service_exit_codes`, `maps_documented_statuses_and_codes`, `suggests_a_short_control_free_hostname`: all pass.
- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- Windows cross-target: `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings`: clean.
- macOS cross-target: same with `CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar --target aarch64-apple-darwin`: clean.
- `python3 scripts/verify.py`: exit 0.

## Evidence

- Acceptance trace: server session create/heartbeat/end and server-derived status in `src/server/sessions.rs` and `tests/attribution.rs`; immutable attribution at commit in `src/server/events.rs` with the seven-column trigger test; rename/assign atomicity and replay in `src/server/agents.rs`; roster identity, collision suffix and cross-tenant 404 in `src/server/roster.rs`; local schema 4 migration and immutable message snapshots in `src/journal.rs`, `src/schema_004.sql`, `src/messages.rs`; fixed local identity and profile identity in `src/session.rs` and `src/snapshot.rs`; `@agent · user@host` and roster on `I` in `src/tui.rs`/`src/ui.rs`.
- Stale state: ended/revoked/device-revoked sessions are always offline; a restart keeps rows and only `last_seen` ages them to offline; profile-channel local rows read `unknown` while online and `offline` when disconnected; local presence never promotes a row.
- Concurrent writes and failed operations: rename and assign run in one `BEGIN IMMEDIATE` transaction; a conflict or `no_eligible_device` writes nothing; a lost response replays by `operation_id`; the membership row-count guard prevents a partial transfer.
- Redaction: server logs contain only method, route template, status and latency; the new masked-label test greps the captured stderr.
- Unsupported platforms: no platform-specific production path was added; the Windows and macOS targets compile under strict Clippy. Native macOS/Windows runtime evidence remains deferred to F-065.

## Platform limits

- Linux is exercised natively, including the real `postquay serve` binary, the local daemon and Unix PTY tests.
- macOS ARM64 and Windows x64 are compile-and-unit-test targets here, cross-checked with strict Clippy; native lifecycle, credential-store, PTY and denied-peer acceptance is deferred to F-065.
- Session-row retention and cleanup are deferred to S08; rename/assign are CLI/API only; remote roster labels stay `unknown` until S04 fetches the server roster in the TUI.

Verdict: clean
