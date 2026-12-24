# S07 sprint-review fix pass 2 (DeepSeek)

Fixed the single Medium finding in `.claude/reviews/S07-sprint-pass-2.md` on `sprint/s07`, keeping the uncommitted fix pass 1 changes. No migration was added or edited: server schema stays 012, local stays 12, and every shipped migration file is byte-identical (S7-R1). No `docs/sprints/as-built/` file was touched. Synthetic data and disposable servers only.

Red evidence was captured in the settled working tree before the fix (the two new tests fail); green evidence is the same tree after the fix.

## 1. Medium: a device that saw a purge could never adopt a new channel reusing the name

**Root cause.** `bindings::apply_purged` kept the local channel row's `name`. The local unique index `channels_scoped_name ON channels(COALESCE(profile_id,'local'), name)` (src/schema_003.sql:20) therefore kept the old display name taken in that profile. Adopting a new remote channel with the same name inserted the same name and was refused `channel_exists` (src/bindings.rs, adoption path). There is no local command that removes the channel row, so the only escape was a new profile. The F-042 "resolve by immutable ID, never by name" rule was defeated by the local name index.

**Fix.** In the same `apply_purged` transaction the row is renamed to a deterministic tombstone name before the observed-state update (src/bindings.rs:726-780):
- `<name>~purged-<first 8 local channel UUID characters>` (src/names.rs:38), with the full local UUID as the fallback if the eight-character suffix is already taken in the profile (src/bindings.rs:1169-1193, src/names.rs:47). The scoped name index is checked inside the transaction.
- `~` is not a valid short-name character, so the tombstone name can never be created as a new channel and cannot collide with one (src/names.rs:11-25, 54-70).
- The rename frees the old display name; a new remote channel gets its own immutable ID on adoption. History, receipts, spool files and `upload_progress` are untouched, `observed_state='purged'` and `last_error='channel_purged'` are kept, and a second purge call is idempotent because a tombstone name is not renamed again.
- `adopt_remote_channel` now rejects a remote name that is not a valid short name, so a server-supplied name can never masquerade as a local tombstone (src/bindings.rs:1432-1437).

**Name rules everywhere a name is parsed.** Creation remains strict: `create_channel`, `pending_remote_channel`, `channel_create` IPC and the TUI create form all require `is_valid_short_name`, so a tombstone name is never created; the freed display name stays a valid short name and can be reused only by a new channel with a fresh ID. Lookups use the wider `is_valid_lookup_name` (a valid short name or a local tombstone):
- `bindings::resolve_channel` accepts a tombstone name for status, detach/export and inspection (src/bindings.rs:103-112).
- IPC `queue_list` accepts and validates the tombstone name with the wider length bound (src/service.rs:4560-4565).
- IPC `roster` and `sync_status` raise the channel-name bound to the lookup length (src/service.rs:5055, 5067); `channel status`, `channel start`/`stop`, `channel detach` and `sync repair` resolve through the same lookup.
- The CLI does not parse or validate channel names itself; it forwards them to the IPC handlers, so it inherits the strict creation rule and the wider lookup rule. The TUI creates channels through the IPC and selects/reads channels by immutable ID; it only truncates the tombstone name for display.
- `bind_path` still requires a valid short name, so a purged row cannot be bound; `set_channel_state`/lifecycle commands still refuse it with `channel_purged` (exit 3).

**Docs.** `docs/removal.md:31` records the rename, the freed name, the fresh-ID adoption, and that status/export/inspection lookups accept the tombstone name while creation does not; `docs/removal.md:35` records that the old history stays readable under `<name>~purged-<id8>`.

**Red evidence.** Before the fix, the new service test failed at `assert_ne!(old_name, "remote")` with `left: "remote", right: "remote"`; the extended exit test failed at `assert!(renamed.starts_with("pilot~purged-"))` printing `pilot`. The same-name adopt could not run because the row still held the name.

**Green evidence and tests.**
- `src/service.rs:21749` `a_purged_channel_frees_its_name_for_a_new_remote_channel`: drives a real `200 removed` tombstone through `apply_tombstone`, asserts the row is renamed, the old message stays readable, a same-name `adopt_remote_channel` succeeds with a fresh local ID, the freed name resolves the new row and the tombstone name resolves the old purged row, the new channel has no old messages, `queue_list` by the tombstone name returns the quarantined `channel_purged` row, and a 32-character channel name produces a 48-character tombstone that `queue_list` still accepts (the old 32-character IPC bound is gone). **Passes.**
- `tests/exit_s07.rs:806-1043` now creates a fresh `pilot` on the live server after the purge with a fresh immutable ID and an open `infra` session, then proves the returning laptop (which confirmed the purge) adopts and binds the new `pilot`, receives the new channel ID, keeps its old history readable under `pilot~purged-<id8>`, and has no old content or quarantine in the new channel. It also proves the tombstone name is found for `channel status` (`channel_purged`, exit 3), `queue list` (one quarantined row) and `channel detach --export` (resolves the same row), that the old row cannot be started, and that the new `pilot` is open with no old quarantine. **Passes.**
- `src/names.rs:124` and `src/names.rs:151` pin the tombstone naming/lookup rules: the display name is freed, the tombstone is never a valid short name, long tombstones fit the lookup bound, and malformed/uppercase/over-long suffixes are not lookup names. **Pass.**
- The existing `a_tombstone_only_proves_a_purge_and_a_404_holds_replay` test was updated to look up the renamed row (src/service.rs:21720-21737). That is the only fix pass 1 test change; the test was wrong under the new contract, not the fix.

## Verification

- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- Windows x86_64-pc-windows-gnu cross Clippy (`LIBSQLITE3_SYS_USE_PKG_CONFIG=1`): exit 0.
- macOS aarch64-apple-darwin cross Clippy with the zig clang/ar wrappers: exit 0.
- `python3 scripts/verify.py`: exit 0. Full log: `/tmp/opencode/s07-fixes2-verify-final.log` (the earlier settled run before the export assertion is `/tmp/opencode/s07-fixes2-verify.log`).
  - 65 `test result: ok` lines; **1209 passed; 0 failed**.
  - S07: 5 stories, 65 total; `sync_agent_skills` 22 skills in sync; Python unittests OK and OK (skipped=3).
  - The three new tests account for 1209 vs the 1206 reported by fix pass 1.
- `git diff --check` and `git diff --cached --check`: clean.

## Not fixed / residual

- A device that never observed the purge (for example a requester whose channel was already archived locally and has no pending rows) may keep the old display name until it probes the tombstone. This pass fixes the confirmed-purge path named in the finding; the archived-requester case is unchanged and is not part of Medium 1.
- Native macOS and Windows acceptance remains deferred to F-065; cross Clippy is not native acceptance.
- The S5-O1 live pilot, off-host restore and S08 retention remain out of scope.
