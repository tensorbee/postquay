# Legacy protocol, assumed v1

**This is a documented assumption, not a specification of the real Desktop/comms
share.** The repository contains no description of the real protocol. S10-O1
records the gap: this document reconstructs the smallest layout consistent with
[docs/system.md](system.md) § Adapter boundary (line 164) and
[docs/delivery.md](delivery.md) § Migration from Desktop/comms. No test, script
or agent reads `~/Desktop` or any real legacy share. Running the inventory
against the real share is an operator step, and a mismatch it reports is an
external gap rather than a defect in this build. The operator may later supply
the real `PROTOCOL.md` to replace the assumption.

The assumed layout carries an explicit `protocol_version`. A reader refuses an
unknown version, a different role set or an unexpected shape and never guesses.

## Layout

```
<share>/
  channel.json
  PROTOCOL.md
  OWNER/
    .lock
    state.json
    <message_id>/
      message.json
      body.txt
      <attachment files>
      manifest.json
    .tmp-<uuid>/            an incomplete publication
  INFRA/ ...
```

`OWNER` and `INFRA` are the only two v1 roles. A share with any other role set is
refused.

## channel.json

```json
{
  "protocol_version": 1,
  "channel_id": "<lowercase hyphenated UUID>",
  "roles": ["OWNER", "INFRA"],
  "poll_interval_ms": 1000,
  "created_at": "2026-01-02T03:04:05.678Z"
}
```

- `protocol_version` is `1`. A different version, a missing version, a
  non-integer version or an unexpected shape is refused with
  `legacy_channel_invalid` at exit 2. An unknown numeric version carries
  `details {protocol_version, supported: [1]}` (S10-R2).
- `channel_id` is a lowercase 36-character hyphenated UUID. A different
  `--channel-id` filter is `legacy_channel_mismatch` at exit 2.
- `roles` must be exactly `OWNER` and `INFRA` in any order.
- `poll_interval_ms` is optional for this reader and defaults to `1000`; F-054
  owns the live bounds.
- `created_at` is RFC 3339 UTC with milliseconds.

## PROTOCOL.md

A human description of the share. A missing, unreadable or non-regular
`PROTOCOL.md` is reported as a problem, not a refusal, because the data layout
is complete without it.

## message.json

```json
{
  "message_id": "<uuid>",
  "thread_id": "<uuid>",
  "parent_id": "<uuid>" | null,
  "sender_role": "OWNER",
  "recipient_role": "INFRA",
  "kind": "question",
  "subject": "synthetic",
  "requires_response": true,
  "created_at": "2026-01-02T03:04:05.678Z",
  "body_file": "body.txt"
}
```

- Every ID is a lowercase 36-character UUID, because the local journal's CHECK
  constraints require 36 characters and the migration preserves original IDs.
- `kind` is one of `question`, `clarification`, `ack`, `answer`, `resolution`
  and `status`.
- `thread_id = message_id` for a root and `thread_id <> message_id` for a reply.
- `subject` is at most 512 characters.
- `body_file` is a safe relative path, normally `body.txt`; `body.txt` is UTF-8
  of at most 65536 bytes. The inventory checks existence and size only and never
  emits body content.
- `created_at` is RFC 3339 UTC with milliseconds.

A malformed or missing `message.json` is a problem. The message is skipped from
the counts and the ordered digest, and the problem names only the share-relative
message directory.

## manifest.json

```json
{
  "files": [
    {"name": "body.txt", "size_bytes": 123, "sha256": "<64 lowercase hex>"},
    {"name": "message.json", "size_bytes": 456, "sha256": "<64 lowercase hex>"}
  ],
  "manifest_digest": "<64 lowercase hex>"
}
```

- `files` lists every file in the message directory except `manifest.json`, in
  a stable order, with a portable basename (no path separator).
- `manifest_digest` is the F-028 rule: SHA-256 over index (1..n), NFC name,
  decimal size and lowercase hex SHA-256 for each entry in order, NUL separated.
  The same `attachments::manifest_digest` helper is used for the journal and the
  share, so both have one digest meaning (S5-R7).
- The inventory verifies the manifest digest, each file's size and SHA-256, a
  manifest entry whose file is absent, and a file that is not listed. A finding
  names the file's 1-based manifest index and digests only, never the
  attachment name.

## state.json

```json
{"processed": ["<uuid>", "..."], "updated_at": "2026-01-02T03:04:05.678Z"}
```

The role's own record of processed message IDs. It is advisory only: the local
journal, never this file, decides what is imported. The inventory reports the
processed count and how many IDs are unknown to the share. A missing state file
is reported as `missing`, a malformed one as a problem.

## Writer and reader discipline

- `.lock` is the role's advisory writer lock (F-054). The inventory reports its
  presence and never creates, opens for write or locks it.
- `.tmp-<uuid>` is a writer's incomplete publication. The inventory reports it
  and never removes it.
- One writer per role. A legacy share has one authoritative transport at a time.
- The adapter writes only inside its own role directory; the peer role directory
  is read-only and the share root is never written. It never creates a substitute
  directory for a missing mount.
- Every inventory read opens files with `OpenOptions::read(true)`, never creates,
  truncates, renames or locks anything, and never creates `.lock`, a temporary
  directory or a substitute directory. The share is byte-identical after a read
  (S10-R3); the tests compare the entry set, bytes, modes and mtimes.
- A symlink or Windows reparse point is refused on every share, role, message and
  file path through `ipc::refuse_reparse`; a symlinked role or message directory
  is reported `symlink_refused` and skipped. An absolute or `..` relative path is
  refused.
- Reading may update atime on some filesystems, so the no-write proof compares
  mtime, mode, size, content digest and the entry set, not atime.

## Inventory report

`postquay legacy inventory --share PATH [--channel-id UUID] --json` is a
standalone read that works with the service stopped, opens no journal and
contacts no daemon. It is refused inside an approved agent session with
`operator_forbidden` (exit 5) before any read.

The `data` object carries:

- `share`: protocol version, channel ID, roles and poll interval.
- `roles`: per role message count, bytes (the total size of the files listed in
  the manifest, excluding `manifest.json`), manifest mismatches, duplicate IDs,
  broken chains, temporary directories, lock presence and the advisory state.
- `messages`: count, bytes, ordered digest, roots, replies and broken chains.
- `duplicates`: message IDs present in more than one role.
- `manifests`: manifest findings with role, share-relative directory, optional
  file index and digests.
- `temporaries`: role and share-relative temporary directory.
- `problems`: content-free codes, role and share-relative path; an entry whose
  name is not valid UTF-8 is reported as `invalid_name` with the role and a
  count only, never the name bytes.
- `complete`: true when the whole share was traversed; a refusal returns no
  report.

`ordered_digest` is SHA-256 over `(created_at, message_id, legacy
manifest_digest)` for every message in stable order, NUL separated. F-055 and
F-056 use the same rule for parity.

The report is redacted (S10-R7): IDs, counts, sizes, digests, role names and
share-relative paths only. It never carries a body, subject, attachment name or
absolute path.

A completed read exits 0 even when it reports problems: a damaged share is a
successful inspection and the operator decides. Only the refusals are non-zero:

| Refusal | Exit | Code |
| --- | --- | --- |
| Missing path or unmounted share | 4 | `legacy_share_unavailable` (retryable) |
| Existing path that is not a directory | 2 | `invalid_request` |
| Missing, unreadable or malformed channel.json, unknown version or wrong role set | 2 | `legacy_channel_invalid` |
| `--channel-id` differs from channel.json | 2 | `legacy_channel_mismatch` |
| Missing `--json` | 2 | `json_required` |
| Approved agent session | 5 | `operator_forbidden` |

## Adapter (F-054)

`postquay legacy attach --share PATH --role OWNER|INFRA --channel NAME --map OWNER=AGENT,INFRA=AGENT --json` binds one stopped local channel to one role. The role map must name two distinct local agents; the adapter creates any missing membership with `origin='local'`. Attach canonicalises the share once, refuses a symlink or reparse point and a `..` path, reads `channel.json` and the role directory read-only and leaves the channel stopped. Attach itself never takes the role lock, removes a temporary or creates anything in the share (S10-R10); only a started adapter takes the lock, writes and removes its own stale `.tmp-*` directories. It never starts the channel and never writes to the peer role.

The role lock is the advisory `<role>/.lock`, created read/write with mode 0600 and taken with `flock` on Unix and `LockFileEx` on Windows through `std::fs::File::try_lock`. A held lock is `legacy_writer_conflict` (exit 6). Only `channel start` takes it; attach never does. The adapter holds it for as long as it may write; `channel stop` releases it, and a crash releases the OS lock. One writer per role is therefore enforced by the operating system, not by a protocol file.

Publication is a temporary directory inside the role directory, `.tmp-<uuid>/`, followed by a rename. The writer writes `message.json`, `body.txt`, the attachment copies and `manifest.json` (the F-028 rule over every file except the manifest), fsyncs every file and the directory where the OS supports it, closes every handle, checks that `<role>/<message_id>` is absent, and renames the directory into place. The absence check matters because Unix `rename` replaces an existing target while Windows refuses it; the writer never relies on replace. A collision is `legacy_conflict {reason:"id_collision"}` (exit 6) and the publish row becomes `failed`. A transient I/O failure leaves `pending` for the next poll; a permanent failure becomes `failed` with a content-free class.

Every `channel.json.poll_interval_ms` (bounded 250–60000, default 1000) the poller scans the peer role directory for completed UUID-named message directories and returns at most 100 new messages per scan. It verifies `message.json`, `manifest.json`, the manifest digest and the body digest, and checks the attachment subset against the F-028 per-file (256 MiB), per-message (16 files and 512 MiB) and scope (4 GiB) bounds before any byte is copied; an over-bound manifest is reported in `last_error` and skipped. A message already in `legacy_ingest` is skipped; a message whose ID is already present through import provenance or a published local message with the same recomputed digest and timestamp is a duplicate and skipped; a manifest mismatch is reported and skipped, never ingested. A peer directory entry whose name is not valid UTF-8 is reported once as a content-free `invalid_name` problem with the peer role only (no name bytes) and skipped, so an unreadable entry cannot silently shorten the scan. A message whose parent or thread root is not local yet is re-checked after a growing, capped backoff (the poll interval doubled up to 60 s) and immediately after a new peer message is ingested. A missing mount or a changed `channel_id` sets `state='frozen'` with `freeze_reason='missing_mount'|'channel_mismatch'`, reports the code and never creates a substitute directory; the poller keeps probing read-only so restoring the mount resumes publication and ingest without an operator command.

`state.json` is written by temp-plus-rename with the newly published ID appended to `processed`. It is advisory and regenerable from `legacy_publish` and `legacy_ingest`; a lost file never causes a replay because the journal's dedup map is authoritative. At start the writer removes only its own `.tmp-*` directories, never a peer's.

A local send is published with `sender_role` equal to our role. A top-level message is addressed to the role mapped to its recipient agent; a parented message is addressed to the other party in its thread (the parent's sender role when that is not the new sender, otherwise the parent's recipient role); a status is addressed to the only peer role. An unmapped agent, or a sender that is the agent of the other role, is `legacy_role_map_conflict` (exit 2) before the local message commits, so the local and share views cannot diverge.

Live ingest preserves the original `message_id`, `thread_id`, `parent_id`, `created_at`, `kind`, `subject`, `body` and the F-028 attachment digest. Attribution is legacy provenance: `actor_agent_name` is the original `OWNER`/`INFRA`, and `actor_account_id`, `username`, `device_id`, `hostname` and `session_id` are `legacy`. Because this is live delivery, not a historical import, the service records `wake::record_delivery` and considers a wake exactly as a local publish does; a stopped channel records `notified = 0` and never requests a wake. The service reserves quota with `spool::reserve` (the same `spool_files` accounting as a local send) and copies the verified bytes on the file pool; every non-inserting outcome (a missing parent, a journal error, a duplicate or a stop/detach) releases the reserved rows and files. A peer message whose ID matches an existing local message is a duplicate when the journal holds matching legacy evidence for it — an import provenance row with the same manifest digest and timestamp, a `legacy_ingest` row with the same digest, or a `legacy_publish` row in state `published` whose writer digest recomputed from the journal equals the share manifest — and writes no second event and no duplicate attachment rows. Without such evidence it is `legacy_conflict` (`reason:"id_collision"`): it writes no ingest row and overwrites nothing.

`postquay legacy detach --channel NAME --json` stops the adapter, releases the lock, marks any pending or held publication `failed` with class `detached`, deletes the attachment row and leaves the channel stopped with its messages, events, attachments and `legacy_ingest` rows intact. It never writes to the share and never deletes share content. The channel can then be attached to another share. Each ingested or published message remembers its share, so what only the earlier share has counts as history without a second copy, and a local cleanup keeps it. `postquay legacy status [--channel NAME] --json` reports IDs, role, protocol version, state (including `retired`), freeze reason, last scan/publish times, pending/published/failed/held and ingested counts, the last error and the operator-facing share root; it never reads a body or subject. `legacy status` and `legacy cutover status` may show the operator's own `share_root` and rollback export directory; every other report, `quarantine.json`, log and wake record stays share-relative or ID-only (S10-R7a).

On an attached channel `agent context` carries `features.legacy` with `role`, `protocol_version`, the supported `capabilities` (`inbox`, `thread`, `send`, `reply`, `resolve`, `receipt`, `attachment`, `wait`) and the `unsupported` list (`claim`, `renew`, `release`, `effect`, `coordination`, `transition`, `transition-preview`, `history`, `purge`, `leave`, `archive`, `restore`). An agent claim, renewal, release, effect, coordination or transition answers `unsupported_legacy` (exit 2) with `details {capability, capabilities}`. Operator `channel leave`, `channel account-leave`, `agent rename|assign`, server-scope history, `job status`, `history cancel`, `channel preview|archive|restore|purge` and `channel purge-approve` answer the same code outside a session and keep `operator_forbidden` (exit 5) inside one. Local `history preview --scope local`, `history apply` and `history policy --scope local` stay available because they evict only this device's cache; `history apply` refuses while any publish row is `pending` or `held` with `legacy_conflict {reason:"pending_publication"}` (exit 6).

## Import (F-055)

`postquay legacy import --share PATH --channel NAME --map OWNER=AGENT,INFRA=AGENT [--dry-run] --json` imports an assumed v1 share into an existing stopped local channel. The target must be a local channel (no profile or remote transport), stopped, with no queued or uncertain outbox row, no held draft and no `pending` legacy publish row; anything else is `legacy_not_isolated` (exit 2) with `reason:"remote"|"running"|"pending_work"` and content-free counts. A `held` publish is allowed because a frozen adapter cannot publish it, so the delta import runs while frozen. The channel is never created here: an absent name is `unknown_channel` (exit 3), and the import never starts the channel. It creates any missing membership for the two mapped agents (`origin='local'`) and never a binding. The map must name exactly `OWNER` and `INFRA` with two distinct local agents; otherwise it is `legacy_role_map_conflict` (exit 2).

The preflight reads the share read-only and verifies everything before any write: `channel.json`, both role directories, every `message.json`, the root rule (`parent_id` absent iff `thread_id = message_id`), the kind set, the status-marker bound, the subject and body bounds, and every manifest and file digest. A malformed descriptor is `legacy_channel_invalid` (exit 2); a malformed message, a digest mismatch, a missing or unlisted file, a manifest over 64 KiB, a duplicate ID in two roles or an over-bound attachment set is `legacy_manifest_mismatch` (exit 8) and nothing is written. A directory entry whose name is not valid UTF-8 cannot be represented in v1: the preflight reports an `invalid_name` problem with the role and a count only, never reads it and never carries its bytes. The filesystem scan (listing both role directories and hashing every manifest, body and attachment) runs on a worker thread so the daemon keeps answering other requests (S5-R3); only the short journal reads, the plan and the batch insert run on the service thread. `--dry-run` performs the same full preflight, hashing every attachment, and returns the same report with `inserted:0`, `dry_run:true` and no batch row, spool file, membership, message or event. Nothing in the share is created, locked, renamed or written, including `.lock` and temporary directories (S10-R3).

Messages are imported parent-first, ordered by `(created_at, message_id)`, so equal timestamps cannot invert a chain. Each imported row keeps the original `message_id`, `thread_id`, `parent_id`, `created_at`, `kind`, `subject` and `body`; `messages.manifest_digest` is the F-028 digest over the attachment subset and `legacy_import_messages.manifest_json` stores the exact legacy manifest bytes (bounded 64 KiB). Attribution is legacy provenance: `sender_agent_id`/`recipient_agent_id` are the mapped agents, `actor_agent_name` is the original `OWNER`/`INFRA`, and every other `actor_*` column is `legacy`; an imported message is never attributed to this device, account or session (S10-R5). One `message_published` event is written per message at the next local sequence, so the message is visible in the local inbox. Every attachment is copied through `spool::reserve` and the F-028 bounds, verified on the file pool, and staged with one `message_attachments` row (`origin='local'`, `verification_state='verified'`).

A reply whose parent or thread root is absent or unimportable is skipped, never imported orphaned, and reported in `unresolved` as IDs and a `reason` (`missing_parent`/`missing_thread`); a later run imports it once the parent exists. A message already present in the channel through import provenance, a live ingest row or a published local message with the same recomputed writer digest and timestamp is skipped; an evicted placeholder (a local trim, an attachment trim or a server retirement) is honoured: it stays empty, gets no attachment row and no body or subject is restored, and it counts in `honoured_retirements` (S10-R6, docs/retention.md:57). A message whose ID matches an existing row but whose manifest digest or timestamp differs is `legacy_conflict {reason:"content_changed"}` (exit 6) and nothing is overwritten.

Idempotency is by original message ID and manifest digest. A second run inserts nothing, writes no batch row, and reports the same `ordered_digest`; F-054's live-ingested messages and our own published messages count as present through their evidence. `ordered_digest` is SHA-256 over `(created_at, message_id, legacy manifest digest)` for every message in the cumulative channel set, the same rule the inventory and F-056 parity use. When there is nothing to insert the run writes nothing at all: no batch row, `inserted:0`, `complete:true`.

A non-empty run inserts one `legacy_import_batches` row `running` and commits chunks of at most 50 messages or 64 MiB, each in one short `BEGIN IMMEDIATE` transaction after the bytes are copied and verified off the service thread. A command that reads the share, here or in a cutover, may take up to an hour, because it checks every message and attachment first. A run is bounded to 500 messages or 256 MiB and reports `has_more`; the operator re-runs until `has_more:false`. A single message may exceed the 256 MiB run budget because the F-028 per-message bound is 512 MiB; it is imported alone and the run reports `has_more` when anything is left. The batch ends `complete` when every eligible message was imported, `partial` when a message is unresolved, `has_more` is true or a concurrent change stopped it, and `abandoned` after a crash or a failed chunk; at service start every interrupted `running` batch is marked `abandoned`, and the next run skips the already-committed IDs. A failed chunk releases its reserved spool rows and files. Only one import runs for a channel at a time; a second concurrent request is `service_busy` (exit 4). While an import is in flight (including the preflight scan), `channel start`, `legacy attach`/`detach`, a local `history apply` trim and a scheduled local trim are refused with `legacy_conflict {reason:"import_running"}` (exit 6), so the deferred chunks cannot commit into a running or adapter-attached channel or race a trim. Each chunk commit re-checks under `BEGIN IMMEDIATE` that the channel is still stopped, has no running adapter and has no lifecycle job in progress; otherwise it writes nothing, releases the reserved rows and ends the batch `partial` with `last_error:"import_running"`, and the next run resumes.

Each role's `state.json` is read but never trusted: the report carries `state:[{role,present,processed,unknown,missing}]` and a `state_incomplete` or `state_unknown` problem. The import still imports every eligible message, so an incomplete state file can never cause a historical request to be replayed, and it never writes `state.json`.

The import writes no `wake_records`, no wake settings, no outbox row, no claim, no held draft and no action, makes no server call and leaves the channel stopped. The report carries IDs, counts, sizes, digests, role names and state words only; it never carries a body, subject, attachment name or absolute path (S10-R7).

| Refusal | Exit | Code |
| --- | --- | --- |
| Missing or unmounted share | 4 | `legacy_share_unavailable` (retryable) |
| Invalid channel.json or role set | 2 | `legacy_channel_invalid` |
| Malformed message, manifest or file digest | 8 | `legacy_manifest_mismatch` |
| Bad or non-distinct role map | 2 | `legacy_role_map_conflict` |
| Profile, running or pending-work target | 2 | `legacy_not_isolated` |
| Changed message under the same ID | 6 | `legacy_conflict` |
| Absent target channel | 3 | `unknown_channel` |
| Missing `--json` | 2 | `json_required` |
| Approved agent session | 5 | `operator_forbidden` |

## Operator runbook

1. Stop both old pollers. Do not mount or copy the real share into a test
   fixture.
2. Run `postquay legacy inventory --share PATH --channel-id UUID --json` once
   against the real share and keep the content-free report.
3. Record every reported mismatch, broken chain, duplicate and temporary
   directory as an external gap for a human decision. A reported mismatch is an
   external gap, not a defect in this build.
4. Use only synthetic shares in tests and development. Never copy real material
   into fixtures.
5. Continue with F-054/F-055 only after the operator accepts the gaps. Never
   delete or modify the source share during migration.

## Cutover and rollback (F-056)

A cutover is one persisted state machine per local channel:
`planned -> frozen -> delta_imported -> parity_ok -> active`, plus
`rolled_back`. Every transition is one `BEGIN IMMEDIATE` compare-and-set on
`legacy_cutovers.state`, so a crash leaves the last committed state and the next
command continues from it; no step is replayed implicitly at service start.
`legacy_cutover_one_open` allows one non-terminal cutover per channel, and a
second one is `legacy_conflict {reason:"cutover_exists"}` (exit 6).

| Command | Effect |
| --- | --- |
| `postquay legacy cutover plan --channel NAME --json` | Reads the attached share read-only and records `plan_at`, `plan_message_count` and `plan_ordered_digest` as `planned`. Idempotent for a planned row; leaves the adapter running. |
| `postquay legacy cutover freeze --channel NAME --json` | Stops this device's adapter, marks every `legacy_publish` row `held`, sets the attachment `frozen` with `freeze_reason='cutover'` and records the freeze watermark, CASing `planned -> frozen`. It never locks or writes a peer role directory or the share. |
| `postquay legacy cutover import-delta --channel NAME --json` | Reuses F-055's bounded, idempotent import on the frozen channel and CASes `frozen -> delta_imported` only when the run ends with `has_more:false` and no content conflict. A reply without its parent does not stop it: parity counts it, and `activate` asks for `--accept-unresolved`. It also accepts `parity_ok` so a peer write after parity can be imported and parity re-run. A re-run after a crash is safe. |
| `postquay legacy cutover parity --channel NAME --json` | Compares counts (total, per role, per kind), ordered IDs by the same `ordered_digest` rule, every per-message legacy manifest digest and the attachment subset digest, attachment digests, the count of non-UTF-8 share names and unresolved-thread IDs digests. A share message counts as present only through matching legacy evidence: a `legacy_import_messages` row, a `legacy_ingest` row with the same manifest digest, or a `legacy_publish` row in state `published` whose writer digest recomputed from the journal equals the share manifest (S10-R8); a digest or timestamp mismatch is `share_unmatched` with IDs and is never silently matched. It writes a content-free report and CASes `delta_imported -> parity_ok` only when every field is equal and `share.invalid_names` is 0; otherwise `legacy_parity_failed` (exit 8) with the mismatched field names and counts, state unchanged. It never compares a body. |
| `postquay legacy cutover activate --channel NAME [--accept-unresolved COUNT] --json` | Re-scans the share read-only off the service thread and refuses with `legacy_conflict {reason:"share_changed"}` (exit 6) when the ordered digest or message count differs from the parity report, and with `reason:"peer_writer_active"` while the peer role's `.lock` exists; both leave the state at `parity_ok`. While the parity report records `unresolved_replies > 0` it refuses `legacy_conflict {reason:"unresolved_replies", count}` unless `--accept-unresolved` equals that count exactly (S10-R9). Otherwise CASes `parity_ok -> active`, records each accepted unresolved reply in `legacy_quarantine` with reason `missing_parent` (ID only), retires the attachment (`state='retired'`, `freeze_reason=NULL`) and leaves the channel stopped as a plain local channel with no role lock. Held publications stay held. |
| `postquay legacy cutover rollback-export --channel NAME --out DIR --json` | Validates `DIR` off the service thread before stopping anything, then stops the channel, selects every post-cutover message not present in `legacy_import_messages`, writes a legacy-layout bundle to `DIR` and CASes to `rolled_back`, then sets the attachment `idle` and returns `held` publications to `pending`. The channel stays stopped. A refused target leaves a running channel running; a write failure after validation leaves it stopped and the error says so. |
| `postquay legacy cutover status --channel NAME --json` | Content-free read of the persisted state, watermarks, parity report, quarantine counts, export directory and whether the peer role's `.lock` exists. It may show the operator's own `share_root` and export directory (S10-R7a); no content or name bytes. |

A channel that was moved over takes any agent and publishes nothing to the
share. A rollback export queues the messages written since the activation for
the share, except those that the old roles cannot represent, before the old
program is used again.

The rollback bundle is a separate operator-named directory, never the source
share: `channel.json` with the original `channel_id`, `protocol_version:1`,
`roles` and `poll_interval_ms`; one role directory per mapped role with
`state.json`; one message directory per representable message with
`message.json`, `body.txt`, attachments and a verified F-028 `manifest.json`;
and `quarantine.json`. The target must be absent or empty, must not be the
share, inside it or contain it (canonical paths, symlinks refused), and every
file is written under a temporary directory inside the target and renamed into
place. The target is validated before the channel is stopped, so a refusal
(`not_empty`, `inside_share`, `write_failed`) leaves a running channel running.
Once the target is validated the channel is stopped; a later write failure
leaves it stopped and returns `legacy_export_failed` with
`details.channel_stopped:true`. After the activation the message tells the
operator to run `postquay channel start NAME` before retrying into a fresh
target. Before it the channel stays frozen for the cutover, a start is refused,
and the export can be repeated into a fresh target at once.

A post-cutover message is representable when its kind is one of the six, its
sender maps to a role, its parent is exported or absent and its ID does not
collide with a share message. Everything else is quarantined with
`unmapped_sender`, `unrepresentable_kind`, `unrepresentable_event`
(`work_transferred`, `coordinator_changed`, claims, handovers, membership and
every other non-`message_published` event), `id_collision`, `missing_parent`,
`outside_thread` or `reserved_file_name` (an attachment is called
`manifest.json`, `message.json` or `body.txt`). The unresolved replies the operator accepted at activation are
already stored as `missing_parent` quarantine rows and are carried in the bundle
(S10-R9). Quarantine rows and `quarantine.json` carry IDs, kinds and reasons
only; they never carry a body, subject, name or path.

A `legacy detach` closes any non-terminal cutover `rolled_back` with no export:
`rollback_reason='detached_before_freeze'` for `planned`/`frozen` and
`detached_after_activation` for `delta_imported`/`parity_ok`/`active`. On daemon
start every cutover from its freeze on keeps the adapter frozen (`cutover`), one
that is only planned leaves it running, and an
`active` one keeps the attachment retired, so a crash between freeze and
activation cannot resume publishing and a crash after activation cannot restart
the adapter.

### Cutover runbook

1. Stop both old pollers. This command can stop only this device's writer;
   `legacy cutover status` reports whether the peer role's `.lock` exists, and
   the operator must confirm the other poller is paused before freezing.
2. `legacy cutover plan`, then `legacy cutover freeze`.
3. Let the legacy side finish its writes, then `legacy cutover import-delta`
   until `has_more:false`.
4. `legacy cutover parity`; investigate every mismatched field before
   continuing.
5. `legacy cutover activate`. It re-scans the share and refuses
   `share_changed` if the peer wrote after parity (run `import-delta` and
   `parity` again) or `peer_writer_active` while the peer role's `.lock`
   exists. That file stays behind when the other program stops, also when it is
   Postquay. Make sure that the program is stopped, then delete the file. If parity reports unresolved replies, review them and pass
   `--accept-unresolved COUNT` with the exact count to record them in
   `legacy_quarantine`; then `channel start` as a plain local channel.
6. Exchange a new test question, attachment, answer and resolution. Keep the
   old share read-only and avoid a bidirectional bridge.
7. To roll back, stop new writes, `legacy cutover rollback-export --out DIR`,
   review `quarantine.json`, reconcile the delta and compare IDs before
   re-enabling the legacy workers. Never delete the source share.

No migration is added by F-053: server 001-015 and local 001-016 stay
byte-identical (S10-R1). F-054 owns local 17, F-055 local 18 and F-056 local 19.
