# F-054 Legacy share adapter — working review pass 1

Owner: deepseek
Branch: sprint/s10
Scope: `postquay legacy attach|detach|status`, the daemon poller/publisher over an assumed v1 share, local migration 17, `features.legacy`, `unsupported_legacy` refusals and live ingest with wake delivery.

## Acceptance

- **Two simulated roles interoperate.** `tests/legacy_adapter.rs::linux::two_roles_interoperate_over_one_share_with_attachments` runs two disposable homes and two daemons over one synthetic share. Both roles attach and start; `OWNER` publishes a question with an attachment; `INFRA` ingests the original `message_id`, `thread_id`, `parent_id`, `created_at`, `kind`, `subject`, `body` and the F-028 attachment digest with `OWNER`/`legacy` provenance and exactly one ingest row; `INFRA` replies; `OWNER` ingests the reply; the resolution round-trips; both detach. The share contains complete message directories and no `.tmp-*` or lock residue, and the publish row settles `published`.
- **Single writer per role.** `tests/service.rs::a_legacy_role_lock_is_held_while_running_and_released_on_stop` holds the role's advisory `.lock` while the first home runs, refuses a second home with `legacy_writer_conflict` (exit 6), and lets the second home attach after `channel stop` releases the OS lock.
- **Publication discipline.** `src/legacy/writer.rs` unit tests cover temp-directory-plus-rename with an absent-target check, stale `.tmp-*` removal only inside the writer's own role, and `state.json` replacement. The writer fsyncs every file and the directory where supported, closes handles before rename, and never writes to the peer role or the share root (S10-R3).
- **Freeze and resume.** `tests/legacy_adapter.rs::linux::a_missing_mount_freezes_writes_and_resumes_publication` removes the mount, observes `state='frozen'` with `freeze_reason='missing_mount'` and `last_error=legacy_share_unavailable`, then restores the mount and observes publication resume without an operator command. A changed `channel_id` freezes with `channel_mismatch` in the channel-mismatch test.
- **Verification before content.** `tests/legacy_adapter.rs::linux::a_manifest_mismatch_is_reported_and_skipped` corrupts a peer manifest and asserts `last_error=manifest_digest_mismatch`, no ingest row and no message. The poller verifies every manifest and file digest before reading a body.
- **Refusals.** Attach refuses a remote/profile channel (`legacy_not_isolated {reason:"remote"}`), a running channel and one with queued, uncertain or held work (`reason:"running"|"pending_work"`), a second attach (`legacy_conflict {reason:"already_attached"}`) and a map without two distinct agents (`legacy_role_map_conflict`). `unsupported_legacy` (exit 2) is asserted for agent claims, coordination, effects and transitions, and for operator `channel leave`, `channel account-leave`, `agent rename|assign`, server-scope history preview/policy/status, `job status` and `history cancel`, with the full capability list.
- **Capability block.** `agent context` on an attached channel carries `features.legacy:{enabled,role,protocol_version,capabilities,unsupported}` with the S10-R2 list; every other channel carries `{"enabled":false}`.
- **Live delivery.** `tests/wake.rs::a_live_legacy_ingest_records_delivery_and_a_stopped_channel_does_not` asserts `received_at` and `notified_at` on a live ingest for the recipient binding and no message and no wake after `channel stop`.
- **Local history stays available.** Local-scope `history preview`, `history policy status` and `history apply` remain usable on an attached channel; `history apply` refuses while a publication is `pending`/`held` with `legacy_conflict {reason:"pending_publication"}`.
- **Migration.** Local schema 17 adds `legacy_attachments`, `legacy_publish` and `legacy_ingest` with the validated columns, CHECK constraints and index. `tests/journal_schema.rs` covers the 16→17 upgrade, a failed 17 that leaves 16 intact, and refusal of a newer schema; server 001-015 and local 001-016 stay byte-identical (S10-R1).

## Findings

No blocking findings. Two non-blocking notes:

1. The Linux interop test asserts two ingest rows in the `INFRA` home because the question and the reply are addressed to it; the `OWNER` home ingests only the reply. That is the correct delivery count, not a missed message.
2. Native macOS and Windows path and lifecycle acceptance remains deferred to F-065. The code is cross-checked with strict Clippy on both targets; the lock uses `File::try_lock` (`flock`/`LockFileEx`) and the writer never relies on Unix replace semantics.

## Verification

- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- Cross-Clippy `x86_64-pc-windows-gnu`: clean.
- Cross-Clippy `aarch64-apple-darwin`: clean.
- `python3 scripts/verify.py`: exit 0; 1,487 tests passed across the workspace suites.
- Focused: `tests/legacy_adapter` 7 passed, `tests/service` 33 passed, `tests/wake` 8 passed, `tests/cli` 29 passed, `tests/journal_schema` 2 passed.
- No real share, credential, keyring, IdP, agent message or environment-gated production hook was used; every share is a synthetic temp fixture (S10-O1, R1).

## Residual risks

- The adapter's Windows and macOS native behaviour (lock, rename, freeze and path handling) is statically checked only; F-065 owns the native acceptance.
- Historical import (F-055) and cutover/rollback (F-056) are out of scope here; live ingest deliberately records delivery and considers a wake, while those stories stay silent.
- A peer that writes an invalid manifest or an incomplete temporary directory is reported and skipped; a damaged share is an external gap for the operator, not a local repair.

Verdict: clean
