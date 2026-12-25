# F-056, Cutover and rollback rehearsal

## Scope

S10, size M. Depends on F-052 (the approved-session path for the post-activation exchange), F-054 (the adapter, attachment and publish queue) and F-055 (import batches and provenance). It delivers a persisted cutover state machine `planned → frozen → delta_imported → parity_ok → active`, with `rolled_back`, driven by `postquay legacy cutover plan|freeze|import-delta|parity|activate|rollback-export --json` plus a content-free `status` read; local 19 for cutover state and quarantine; and the sprint exit demonstration `tests/exit_s10.rs`. Freeze stops this device's adapter writer and records a watermark and never modifies the source share. The delta import reuses F-055. Parity compares counts, ordered IDs, digests and unresolved threads. A crash between freeze and activation resumes from the persisted state. The rollback export writes post-cutover events in the legacy layout to a separate operator-named directory, never into the source share, and quarantines unrepresentable events for the operator's decision. It adds no server route or migration, contacts no server, trims nothing, purges nothing and never deletes the source share.

Docs: docs/delivery.md § Migration from Desktop/comms step 4 (pause both old pollers, freeze writes, import the delta, rerun parity, record a final watermark, enable the new channel, exchange a new test question, attachment, answer and resolution, keep the old share read-only, avoid a bidirectional bridge) and step 5 (stop new writes, export post-cutover events, verify which events can be represented in v1, reconcile the delta and compare IDs before re-enabling legacy workers, hold unrepresentable multi-agent events separately, never delete the source share); docs/system.md § Adapter boundary (line 164: one authoritative transport, freeze on mismatch, no substitute directory); docs/retention.md § Synchronisation and recovery closing paragraph (line 57); docs/removal.md § Production procedure (never delete the source share); docs/coordination.md § Three separate choices and § Handover protocol (claims, handovers and coordinator changes are not representable in v1); docs/hld/16-development-backlog.md § S10 F-056.

Affected paths: new `src/schema_019.sql`; `src/journal.rs` (`SCHEMA_VERSION = 19`, `V19_TABLES`, `V19_COLUMNS`, index validation); new `src/legacy/cutover.rs` (state machine, parity, rollback export, quarantine); reuse of `src/legacy/writer.rs` (export writer), `src/legacy/share.rs` (read-only inventory/parity), `src/legacy/import.rs` (delta reuse); `src/service.rs` (`legacy_cutover_*` dispatch, freeze stops the adapter and holds publishes, activate/rollback transitions, startup state read); `src/cli.rs` (`legacy cutover` parsing and budgets); `src/domain.rs` (codes and exits); tests new `tests/legacy_cutover.rs`, `tests/exit_s10.rs`; extensions to `tests/journal_schema.rs`, `tests/cli.rs`; `docs/legacy-protocol.md`; `README.md`.

Explicitly outside: a server migration or route, a real migration of the real share, a bidirectional bridge, any deletion of the source share, any change to F-054's live discipline or F-055's import guarantees, and any remote import.

## Design

**Prior decisions.** S3-R1 (no hooks); S5-R3 (file work off the service thread); S5-R7 (manifest digest); S6-R1; S7-R1 (migration ownership); S7-R11 and S8-R11 (fixtures, not clocks); S8-R12 (agents excluded from history); S9-O1 (no real host); S9-R1 (server 016 is unused and local 17 is unused at S09 close); S9-R7 (exit test budget, no skip); S9-R8 (content-free). F-056 owns local 19; server stays 015; local 16, 17 and 18 are F-051, F-054 and F-055. Local 19 is the minimum: cutover state references F-055's `legacy_import_batches` and cannot live in 17 or 18.

**Local 19.**

```sql
CREATE TABLE legacy_cutovers (
    cutover_id TEXT PRIMARY KEY CHECK(length(cutover_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    legacy_channel_id TEXT NOT NULL CHECK(length(legacy_channel_id) = 36),
    share_root TEXT NOT NULL,
    role TEXT NOT NULL CHECK(role IN ('OWNER','INFRA')),
    role_map_json TEXT NOT NULL CHECK(length(role_map_json) BETWEEN 2 AND 4096),
    state TEXT NOT NULL CHECK(state IN
        ('planned','frozen','delta_imported','parity_ok','active','rolled_back')),
    plan_at TEXT NOT NULL,
    plan_message_count INTEGER NOT NULL CHECK(plan_message_count >= 0),
    plan_ordered_digest TEXT NOT NULL CHECK(length(plan_ordered_digest) = 64),
    freeze_at TEXT,
    freeze_message_count INTEGER CHECK(freeze_message_count >= 0),
    freeze_ordered_digest TEXT CHECK(freeze_ordered_digest IS NULL OR length(freeze_ordered_digest) = 64),
    delta_batch_id TEXT REFERENCES legacy_import_batches(batch_id) ON DELETE RESTRICT,
    parity_at TEXT,
    parity_report_json TEXT CHECK(parity_report_json IS NULL OR length(parity_report_json) BETWEEN 2 AND 8192),
    activated_at TEXT,
    rolled_back_at TEXT,
    rollback_export_dir TEXT,
    rollback_report_json TEXT CHECK(rollback_report_json IS NULL OR length(rollback_report_json) BETWEEN 2 AND 8192),
    rollback_reason TEXT,
    updated_at TEXT NOT NULL
) STRICT;

CREATE UNIQUE INDEX legacy_cutover_one_open
    ON legacy_cutovers(channel_id) WHERE state <> 'rolled_back';

CREATE TABLE legacy_quarantine (
    cutover_id TEXT NOT NULL REFERENCES legacy_cutovers(cutover_id) ON DELETE CASCADE,
    item_id TEXT NOT NULL CHECK(length(item_id) = 36),
    item_kind TEXT NOT NULL,
    reason TEXT NOT NULL CHECK(reason IN
        ('unmapped_sender','unrepresentable_kind','unrepresentable_event',
         'id_collision','missing_parent','outside_thread')),
    detail_json TEXT CHECK(detail_json IS NULL OR length(detail_json) BETWEEN 2 AND 4096),
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (cutover_id, item_id, reason)
) STRICT;
```

A failed 19 leaves 18; `journal.rs` validates both tables, their columns and the partial unique index.

**States and commands.**

- `plan`: requires a legacy-attached channel (F-054). Reads the share with F-053's reader, records `plan_at`, `plan_message_count`, `plan_ordered_digest`, the share root, role and role map, and writes one row `planned`; it is idempotent for a `planned` row (returns it and writes nothing). A second non-terminal cutover for the channel is `legacy_conflict {reason:"cutover_exists"}` (6). It leaves the adapter running.
- `freeze`: CAS `planned → frozen`; stops this device's adapter (F-054 `Stop`), sets `legacy_attachments.state='frozen'` and `freeze_reason='cutover'`, marks every `legacy_publish` row `held`, cancels pending wakes, and records `freeze_at`, `freeze_message_count` and `freeze_ordered_digest` from a read-only inventory. It never takes a lock in a peer role directory, never writes to the share and never modifies it. docs/delivery.md step 4 requires the operator to pause the other role's poller too; this command can only stop this device's writer, and `status` reports whether the peer role's `.lock` is present as an operator check (see Open decisions).
- `import-delta`: requires `frozen` or `delta_imported`; runs F-055's import on the same channel and share (bounded and idempotent), records `delta_batch_id`, and CASes to `delta_imported` when the import is `complete` with `has_more:false` and no content conflict. A re-run after a crash is safe.
- `parity`: requires `delta_imported` or `parity_ok`; reads the share and the import channel and compares counts (total, per role, per kind), ordered IDs (the same `ordered_digest` rule), manifest digests (the share's legacy manifest digest against `legacy_import_messages.manifest_digest`, the attachment subset against `messages.manifest_digest`, and the ordered digest), attachment digests and unresolved threads (count and IDs digest). It writes a content-free `parity_report_json` and CASes `delta_imported → parity_ok` only when every field is equal; otherwise `legacy_parity_failed` (8) with the mismatched field names and counts, state unchanged.
- `activate`: CAS `parity_ok → active`; records `activated_at`, retires the attachment (`legacy_attachments.state='retired'`, `freeze_reason=NULL`) so the adapter is off, `channel start` runs the channel locally with no role lock and the share stays read-only, keeps every `held` publish, and leaves the channel stopped so the operator starts it as a plain local channel. It never writes to the share.
- `rollback-export`: requires `frozen`, `delta_imported`, `parity_ok` or `active`; stops the channel, selects every post-cutover event (events after `activated_at`, or every `message_published` message not present in `legacy_import_messages` before activation), and writes a legacy-layout bundle to the operator-named `--out DIR` (a separate directory, never the source share): `channel.json` with the original `channel_id`, `protocol_version:1`, `roles` and `poll_interval_ms`; one role directory per mapped role with `state.json`; one message directory per representable message with `message.json`, `body.txt`, attachments and `manifest.json` (the F-028 rule over every file except the manifest); and `quarantine.json` listing every unrepresentable item. It verifies every written manifest, refuses an `--out` that is the share root or inside it (`legacy_export_failed`, 2, `reason:"inside_share"`), refuses a non-empty target (`reason:"not_empty"`), writes temp directories inside the target and renames them into place, and records `rollback_export_dir`, `rollback_report_json` (counts and digests) and `rolled_back_at`, CASing to `rolled_back`. It then re-enables the adapter (`legacy_attachments.state='idle'`, `freeze_reason=NULL`), returns `held` publishes to `pending`, and leaves the channel stopped (docs step 5: reconcile and compare IDs before re-enabling legacy workers).
- `status`: a content-free read of the current state, timestamps, watermark counts and digests, the parity report, quarantine counts and the export directory.

**Representability and quarantine.** A post-cutover message is representable when its kind is one of the six, its sender agent maps to a role, its parent (if any) is in the exported set or absent, and its `message_id` does not collide with an existing share message. Everything else is quarantined with a reason: `unmapped_sender`, `unrepresentable_kind`, `unrepresentable_event` (any event kind other than `message_published`, including claims, handovers, coordinator changes and membership events), `id_collision`, `missing_parent` or `outside_thread`. Quarantine rows carry `item_id`, `item_kind`, `reason`, `recorded_at` and bounded IDs only; `quarantine.json` carries the same and never a body, subject, name or path. The export does not invent a v1 representation and does not write quarantined items into the bundle; the operator decides (docs step 5).

**Crash resume.** Every transition is one `BEGIN IMMEDIATE` CAS on `legacy_cutovers.state`; a crash leaves the last committed state. On daemon start the service reads every non-terminal cutover: for `planned`/`frozen`/`delta_imported`/`parity_ok` it keeps the adapter frozen (`freeze_reason='cutover'`); for `active` it keeps the attachment `retired`. A crash between freeze and activation therefore cannot resume publishing, and a crash after activation cannot restart the adapter. The next command continues from the persisted state; no command is replayed implicitly, and `import-delta`, `parity` and `rollback-export` are idempotent, so re-running after a crash is safe.

**Detach and abandonment.** `legacy detach` (F-054) closes any non-terminal cutover `rolled_back` with no export: `rollback_reason='detached_before_freeze'` for `planned`/`frozen`, `rollback_reason='detached_after_activation'` for `delta_imported`/`parity_ok`/`active`. A `planned` or `frozen` cutover can be abandoned this way, which stops the adapter and leaves the operator to re-enable the legacy workers. No share write is made.

**Errors and exits.** `legacy_share_unavailable` (4), `legacy_channel_invalid` (2), `legacy_conflict` (6, `reason` `cutover_exists|state|share_changed`), `legacy_parity_failed` (8), `legacy_export_failed` (2, `reason` `not_empty|inside_share|write_failed`), `legacy_not_isolated` (2), `legacy_manifest_mismatch` (8), `unknown_channel` (3), `operator_forbidden` (5), `json_required` (2).

**Failure and rollback.** A failed 19 leaves 18. A parity failure leaves `delta_imported` and writes nothing to the share. An export failure leaves the state unchanged and the attachment in its prior state (`frozen` before activation, `retired` after); the operator retries. A rollback never deletes the source share or any local message. A newer schema refuses a downgrade, so the pre-cutover journal copy is the binary rollback.

**Platform matrix.** Linux native for `tests/exit_s10.rs` (the approved-session path is Linux-only until F-065) and the two-daemon rehearsal; Windows x64 and macOS ARM64 strict cross Clippy plus unit tests for the export writer and the state CAS; native macOS and Windows acceptance is deferred to F-065. The exit test has no Secret Service, no server, no OIDC issuer and no skip path; it must finish well under 120 s (S9-R7).

## Tests

**Acceptance demonstration.** "Recover from a failure between freeze and activation. Quarantine unrepresentable events and document the operator decision before any real cutover." `tests/exit_s10.rs` (`#![cfg(target_os = "linux")]`, no skip): builds a synthetic two-role share in a temp directory; runs the inventory; imports twice and compares hashes and unresolved threads; starts two homes and two daemons and proves the roles interoperate with a question, an attachment, an answer and a resolution; writes a legacy-side delta before the freeze watermark; freezes; hashes the share tree; imports the delta; checks parity; simulates a crash between freeze and activation by killing the daemon and restarting it, then resumes `import-delta`/`parity`; activates; exchanges a new question, attachment, answer and resolution through approved sessions; exports a rollback to a separate directory and proves the source share tree hash never changed; asserts `quarantine.json` lists a seeded unrepresentable event (a `work_transferred` row inserted while the daemon is stopped, S7-R11/S8-R11) and carries no content; asserts the export manifests verify and the bundle is outside the share; asserts the whole run is under 120 s and never prints SKIPPED. `tests/legacy_cutover.rs` covers the state machine (plan idempotent, freeze stops the adapter and holds publishes, delta import, parity equal and mismatched, activate refused from a wrong state, rollback from each state, detach closing a planned cutover), the parity fields, the quarantine reasons, the export layout and manifests, the non-empty and inside-share refusals, the crash-resume CAS, and no share writes (hash before and after each read-only command). `tests/journal_schema.rs` proves 18→19, the tables and index, and a failed 19 leaves 18. `tests/cli.rs` covers the exact spellings, budgets, `--json` and the exit mapping. `tests/local_trim.rs` proves a repeat delta import honours a retirement. Run focused `cargo test --locked --test exit_s10`, strict Clippy/build on all three targets and `python3 scripts/verify.py`.

## Risks

The state machine must be durable and compare-and-set, or a crash between freeze and activation could resume publishing into a share that is supposed to be read-only. Freeze must stop this device's writer and hold pending publishes, and it cannot prove the peer's poller is paused; the runbook must make that an operator step. Parity must compare the same ordered digest rule on both sides and exclude post-cutover messages, or it would compare different universes. The rollback export must never write into the source share, must refuse a target inside it or a non-empty target, and must verify every manifest it writes. Unrepresentable events must be quarantined with IDs and reasons only, never invented as v1 messages. The exit test must not skip and must stay under 120 s; it uses no Secret Service, no server and no OIDC issuer. No clock override and no environment hook (S3-R1, S7-R11, S8-R11).

## Documentation

Update `docs/legacy-protocol.md` with a cutover and rollback section: the six states, the watermark, the freeze rule, the delta import, the parity fields, the rollback bundle layout, the quarantine reasons and the operator runbook (pause both pollers, freeze, import the delta, parity, activate, exchange the test work, export the rollback, compare IDs before re-enabling the legacy workers, never delete the source share). Update docs/delivery.md § Migration from Desktop/comms steps 4 and 5 with the exact commands, the persisted state machine, the parity comparison, the rollback export and the quarantine decision. Update docs/system.md § Adapter boundary with the "freeze for cutover" reason and the one-transport rule. Update docs/removal.md § Production procedure with "a rollback export never writes into the source share and never deletes it". Update docs/retention.md § Synchronisation and recovery closing paragraph with the delta-import retirement rule. Update docs/experience.md § Day-to-day controls with the cutover state and the quarantine report. Update `README.md` and `postquay --help` with the new commands. Update docs/hld/16-development-backlog.md § F-056 with the acceptance evidence. Record evidence in `docs/sprints/as-built/S10/F-056.md`: local 19, the exit demonstration, the crash-resume proof, the parity and quarantine evidence, the unchanged share hash, no server migration and native macOS/Windows acceptance deferred to F-065. Do not change ledger status here.

**Open decisions.**

- **Freeze scope.** Recommended: freeze only this device's adapter writer and record a watermark, while `status` reports whether the peer role's `.lock` is present as an operator check; docs/delivery.md step 4 says "pause both old pollers", but this tool cannot reach another machine and must not take a peer's lock. Alternative: refuse `freeze` unless the peer's lock is absent, which a crashed peer would make impossible and which cannot prove a lock is held without taking it.
- **Additive status read.** Recommended: add `legacy cutover status` as a content-free read, because the operator and the crash-resume demonstration need the persisted state; alternative: fold it into `plan`, which would make a read write a row or fail when no cutover exists.
- **Pending publishes at freeze.** Recommended: mark every `legacy_publish` row `held` at freeze and return it to `pending` only at rollback, so a frozen writer cannot publish later; alternative: leave them `pending`, which would publish them if the adapter restarted before activation.
- **Rollback bundle layout.** Recommended: a legacy-layout directory (`channel.json`, role directories, message directories with manifests, `quarantine.json`) in the operator-named target, so the legacy workers can consume it; alternative: a flat JSON event list, which the legacy protocol does not define and would need a converter.
- **Crash resume.** Recommended: durable CAS plus "the next command continues", with no automatic replay on start; alternative: auto-resume on daemon start, which would run a cutover step the operator did not ask for.
- **Exit-test gating.** Recommended: `#![cfg(target_os = "linux")]` with no skip path, because approved sessions are Linux-only until F-065 and the test needs no Secret Service; the brief says it must never be skipped, and on Linux it never is. Alternative: a portable test that would need a Windows session path that does not exist yet, or a skip path that would hide the evidence.
- **Parity scope.** Recommended: counts, ordered IDs, per-message and ordered manifest digests, attachment digests and unresolved threads, excluding post-cutover messages; alternative: compare bodies too, which would put content in the report and is forbidden (S9-R8).
