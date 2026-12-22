# F-022 working review, pass 1 (deepseek)

I reviewed the uncommitted F-022 diff on `sprint/s03` against the approved plan and the S03 rulings R1–R12. I read:

- `src/schema_003.sql`, `src/journal.rs` and the migration tests in `src/journal.rs` and `tests/journal_schema.rs`
- `src/profiles.rs`, `src/bindings.rs`, `src/service.rs`, `src/cli.rs`, `src/domain.rs`, `src/client/mod.rs`, `src/client/http.rs`
- `src/snapshot.rs`, `src/tui.rs`, `src/ui.rs` and their TestBackend/unit tests
- `tests/profiles.rs`, `tests/cli.rs`, `tests/service.rs`
- `README.md`, `docs/system.md`, `docs/experience.md`, `docs/agents.md` and `docs/digitalocean.md`

## Traced

- **Local schema 3 (R9):** one migration transaction adds `channels.profile_id` (`REFERENCES profiles`, `ON DELETE RESTRICT`), `remote_channel_id`, `remote_operation_id`, `remote_agent_name`, `remote_visibility`, the profile-scoped name index, the per-profile remote-ID index, the profile index and `memberships.visible_from_seq`. Existing channels become local `NULL/NULL`; existing memberships default to 1. Opening refuses a newer schema, an unversioned nonempty database and an incomplete version-3 journal before changing settings. The real schema-2 upgrade test builds version 2 through the checked-in migrations, seeds a channel, membership and profile, migrates to 3, asserts preservation, reopens twice, and covers incomplete v3, failed v3 and refused v4.
- **No sidecar (R10):** profile state lives in the journal and in service memory only. There is no `profiles.json`. `ProfileRuntime::restore` reloads signed-in rows, probes the injected credential store, marks `locked` or `reauth_required` and pauses only that profile's channels; access tokens are absent after restart.
- **Profile CLI:** `profile list [--all]` merges journal rows with in-memory connection state and includes logged-out rows only with `--all`. `profile logout` accepts an already-revoked credential, deletes the store entry, marks the row `logged_out`, pauses its channels and keeps the row while channels reference it. `login_complete` reuses the existing `profile_id` for a logged-out row and resumes only that profile's channels.
- **Remote create:** `channel create NAME --profile NAME --agent AGENT [--team-open]` validates names and the profile, inserts a provisioning row with `observed_state='provisioning'`, persists a client `operation_id` before the request, sends `{name, visibility, agent, operation_id}` to `POST /v1/channels`, then commits the remote ID and membership in a second transaction. A retry for the same pending name reuses the stored operation ID. A remote `channel_exists` with no matching membership deletes the pending row and reports `channel_create_conflict`.
- **Remote join:** `channel join --profile NAME [--stdin] [--yes]` reads the invitation masked from a terminal (raw mode, no echo) or one bounded line from stdin, parses `postquay://<origin>/join/<uuid>#<secret>` with a valid origin and a well-formed 32-byte base64url secret, and rejects a different scheme, host, port, missing secret or control characters before any network call. It previews without consumption, refuses an origin mismatch (`invitation_origin_mismatch`) and an organisation mismatch (`profile_org_mismatch`), requires confirmation or `--yes`, then redeems. Success writes the channel, remote ID, membership and `visible_from_seq` in one transaction; a local write failure reports `local_record_failed` and the next `channel list --all` adopts by remote ID. The invitation is never echoed in a response or error. The end-to-end test exercises both `--stdin` and a real pseudo-terminal: the masked prompt appears, the invite secret is absent from the PTY output, the confirmation prompt is shown and the join succeeds.
- **Registry and roster:** `channel list --all` returns local channels first then profile name and channel name, each with `channel_id`, `name`, `profile`, `profile_id`, `remote_channel_id`, `generation`, `desired`, `observed`, `connection`, `binding_count` and `visible_from_seq`, plus a top-level `profiles` array. Bare `channel list` stays `unsupported_command`. `roster --json` lists local memberships with agent IDs, names, binding counts and desired/observed state.
- **Reconciliation:** startup replays provisioning rows with their persisted operation ID and never blocks on an unreachable server; `channel list --all` performs the full `GET /v1/channels` reconciliation, adopts memberships with no local row stopped and offline, and reports `ambiguous_remote_channel` when several remote channels share a name without a local row. Orphaned remote channels are adopted or reported, never deleted.
- **Isolation:** a 401 forces exactly one refresh using the stored refresh secret, persists the rotated secret before use, and a second 401 or failed refresh marks only that profile `reauth_required` and pauses only its channels; a locked or missing store marks it `locked`. Local channels and other profiles keep running. `remote_message_guard` fails `reauth_required` or `locked` before any write and `unsupported` for remote reads and sends until F-023, and never touches a local channel.
- **Remote reads and sends:** `context` carries profile, profile ID, organisation ID, remote channel ID and connection. `inbox`, `thread`, `send` and `reply` on a remote channel fail `unsupported` without a local write or server request.
- **TUI:** the snapshot gains a `profiles` array and per-channel profile, profile ID, remote channel ID, connection and `visible_from_seq`. Channels are grouped under `LOCAL` and `PROFILE NAME · connection` headers while selection stays bound to `channel_id`; the persistent bar shows `profile: NAME · online|offline|reauth_required|local`. Stale, overflow, paused and pending gates are unchanged.
- **Errors and exit codes:** new codes are wired in `domain::ErrorBody::exit_code` and `cli::service_exit_code`; `organisation_required` (2) and `org_membership_required` (5) are extracted from the exchange error body and printed before exit.
- **R1:** no environment-gated hooks were added to the production binary. The end-to-end test uses the existing disposable Secret Service pattern and prints `SKIPPED: no disposable Secret Service` when unavailable.

## Findings

1. **Low, deviation, deliberate.** The plan's SQL block did not include `channels.remote_operation_id`, `remote_agent_name` or `remote_visibility`. The settled coordinator decision requires the client `operation_id` to be persisted before `POST /v1/channels`; the agent and visibility are persisted so a crash replay sends the exact same body. The migration adds those three columns and the V3 completeness check includes them. This is a schema addition beyond the plan's excerpt, not a contract change.
2. **Low, deviation, deliberate.** The plan lists `channel_join` IPC only. A read-only `channel_join_preview` IPC command was added so the CLI can print the preview and ask for confirmation before the daemon redeems. It performs no write and no invitation consumption.
3. **Low, deviation, deliberate.** The plan's reconciliation wording names `(org, name, creator)`; the settled decision replaces that with replay by persisted operation ID. The implementation replays the stored ID and body, and uses the remote channel list only for adoption and ambiguity reporting. This matches the settled decision and F-021's replay contract.
4. **Low, fixed during the pass.** `remote_channel_create` exceeded Clippy's argument limit; an explicit `allow(clippy::too_many_arguments)` documents the injected daemon wiring rather than hiding it in an ad-hoc struct.
5. **Low, fixed during the pass.** `parse_invitation` originally lived in `service.rs`; it was moved to `client::parse_invitation` with a zeroizing secret so the parser is unit-tested on every target and the CLI/daemon share one implementation.
6. **Info, environment.** The Linux end-to-end test runs inside a disposable `dbus-run-session` with a temporary `gnome-keyring-daemon`; it never touches the developer keyring. macOS and Windows native credential-store, PTY and TUI acceptance remains deferred to F-065. Windows GNU and macOS ARM64 strict Clippy cross-checks pass in this checkout with the provided Zig/MinGW toolchain.
7. **Info, process.** `docs/sprints/as-built/` is owned by the sprint integrator and was not edited here. The integrator should record the F-022 evidence and link it from the backlog.

## Retests (Linux)

- Focused unit tests: `cargo test --locked --bin postquay` — 310 passed, 0 failed.
- Focused migration tests: `cargo test --locked --test journal_schema` — 1 passed, 0 failed.
- Focused end-to-end registry test: `cargo test --locked --test profiles` — 1 passed, 0 failed (real server, daemon, synthetic issuer and disposable Secret Service; stdin and masked PTY join paths, registry, isolation, re-login and secret sweep).
- `cargo test --locked` — 414 test runs, 0 failed (310 unit, 14 auth, 10 CLI, 1 credential-store, 1 journal schema, 2 lifecycle, 1 profiles, 12 server, 8 server membership, 8 server tenancy, 27 service, 13 session, 7 TUI).
- `cargo fmt --check` — pass.
- `cargo clippy --locked --all-targets -- -D warnings` — pass.
- Cross-target strict Clippy `x86_64-pc-windows-gnu` — pass.
- Cross-target strict Clippy `aarch64-apple-darwin` — pass.
- `python3 scripts/verify.py` — exit 0.

Verdict: clean
