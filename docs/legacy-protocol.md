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
- `problems`: content-free codes, role and share-relative path.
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

`postquay legacy attach --share PATH --role OWNER|INFRA --channel NAME --map OWNER=AGENT,INFRA=AGENT --json` binds one stopped local channel to one role. The role map must name two distinct local agents; the adapter creates any missing membership with `origin='local'`. Attach canonicalises the share once, refuses a symlink or reparse point and a `..` path, reads `channel.json` read-only, takes the role lock briefly, removes only its own stale `.tmp-*` directories and leaves the channel stopped. It never starts the channel and never writes to the peer role.

The role lock is the advisory `<role>/.lock`, created read/write with mode 0600 and taken with `flock` on Unix and `LockFileEx` on Windows through `std::fs::File::try_lock`. A held lock is `legacy_writer_conflict` (exit 6). The adapter holds it for as long as it may write; `channel start` acquires and holds it, `channel stop` releases it, and a crash releases the OS lock. One writer per role is therefore enforced by the operating system, not by a protocol file.

Publication is a temporary directory inside the role directory, `.tmp-<uuid>/`, followed by a rename. The writer writes `message.json`, `body.txt`, the attachment copies and `manifest.json` (the F-028 rule over every file except the manifest), fsyncs every file and the directory where the OS supports it, closes every handle, checks that `<role>/<message_id>` is absent, and renames the directory into place. The absence check matters because Unix `rename` replaces an existing target while Windows refuses it; the writer never relies on replace. A collision is `legacy_conflict {reason:"id_collision"}` (exit 6) and the publish row becomes `failed`. A transient I/O failure leaves `pending` for the next poll; a permanent failure becomes `failed` with a content-free class.

Every `channel.json.poll_interval_ms` (bounded 250–60000, default 1000) the poller scans the peer role directory for completed UUID-named message directories and returns at most 100 new messages per scan. It verifies `message.json`, `manifest.json`, the manifest digest and the body digest, and checks the attachment subset against the F-028 per-file (256 MiB), per-message (16 files and 512 MiB) and scope (4 GiB) bounds before any byte is copied; an over-bound manifest is reported in `last_error` and skipped. A message already in `legacy_ingest` is skipped; a manifest mismatch is reported and skipped, never ingested. A message whose parent or thread root is not local yet is re-checked after a growing, capped backoff (the poll interval doubled up to 60 s) and immediately after a new peer message is ingested. A missing mount or a changed `channel_id` sets `state='frozen'` with `freeze_reason='missing_mount'|'channel_mismatch'`, reports the code and never creates a substitute directory; the poller keeps probing read-only so restoring the mount resumes publication and ingest without an operator command.

`state.json` is written by temp-plus-rename with the newly published ID appended to `processed`. It is advisory and regenerable from `legacy_publish` and `legacy_ingest`; a lost file never causes a replay because the journal's dedup map is authoritative. At start the writer removes only its own `.tmp-*` directories, never a peer's.

A local send is published with `sender_role` equal to our role. A top-level message is addressed to the role mapped to its recipient agent; a parented message is addressed to the other party in its thread (the parent's sender role when that is not the new sender, otherwise the parent's recipient role); a status is addressed to the only peer role. An unmapped agent is `legacy_role_map_conflict` (exit 2) before the local message commits, so the local and share views cannot diverge.

Live ingest preserves the original `message_id`, `thread_id`, `parent_id`, `created_at`, `kind`, `subject`, `body` and the F-028 attachment digest. Attribution is legacy provenance: `actor_agent_name` is the original `OWNER`/`INFRA`, and `actor_account_id`, `username`, `device_id`, `hostname` and `session_id` are `legacy`. Because this is live delivery, not a historical import, the service records `wake::record_delivery` and considers a wake exactly as a local publish does; a stopped channel records `notified = 0` and never requests a wake. The service reserves quota with `spool::reserve` (the same `spool_files` accounting as a local send) and copies the verified bytes on the file pool; every non-inserting outcome (a missing parent, a journal error, a duplicate or a stop/detach) releases the reserved rows and files. A peer message whose ID matches an existing local message but whose manifest digest differs is `legacy_conflict` (`reason:"id_collision"`): it writes no ingest row and overwrites nothing; a matching digest is a duplicate with no second event and no duplicate attachment rows.

`postquay legacy detach --channel NAME --json` stops the adapter, releases the lock, marks any pending or held publication `failed` with class `detached`, deletes the attachment row and leaves the channel stopped with its messages, events, attachments and `legacy_ingest` rows intact. It never writes to the share and never deletes share content. `postquay legacy status [--channel NAME] --json` reports IDs, role, protocol version, state (including `retired`), freeze reason, last scan/publish times, pending/published/failed/held and ingested counts, the last error and the operator-facing share root; it never reads a body or subject.

On an attached channel `agent context` carries `features.legacy` with `role`, `protocol_version`, the supported `capabilities` (`inbox`, `thread`, `send`, `reply`, `resolve`, `receipt`, `attachment`, `wait`) and the `unsupported` list (`claim`, `renew`, `release`, `effect`, `coordination`, `transition`, `transition-preview`, `history`, `purge`, `leave`, `archive`, `restore`). An agent claim, renewal, release, effect, coordination or transition answers `unsupported_legacy` (exit 2) with `details {capability, capabilities}`. Operator `channel leave`, `channel account-leave`, `agent rename|assign`, server-scope history, `job status`, `history cancel`, `channel preview|archive|restore|purge` and `channel purge-approve` answer the same code outside a session and keep `operator_forbidden` (exit 5) inside one. Local `history preview --scope local`, `history apply` and `history policy --scope local` stay available because they evict only this device's cache; `history apply` refuses while any publish row is `pending` or `held` with `legacy_conflict {reason:"pending_publication"}` (exit 6).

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

No migration is added by F-053: server 001-015 and local 001-016 stay
byte-identical (S10-R1). F-054 owns local 17, F-055 local 18 and F-056 local 19.
