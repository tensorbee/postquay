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
