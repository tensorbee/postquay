# F-053, Read-only legacy inventory

## Scope

S10, size S. Depends on F-028 (manifest digest rule, SHA-256 helpers, portable names). It delivers two things: `docs/legacy-protocol.md`, the assumed v1 Desktop/comms layout reconstructed only from docs/system.md:164 and docs/delivery.md § Migration from Desktop/comms, with an explicit `protocol_version`; and `postquay legacy inventory --share PATH [--channel-id UUID] --json`, a read-only report of channel identity, sender roots, role state, temporary directories, manifests, thread and parent links, duplicate IDs and broken chains. It writes nothing anywhere, opens no journal, contacts no daemon, owns no migration and never reads the real Desktop share.

Docs: docs/system.md § Adapter boundary (line 164: channel.json, PROTOCOL.md, sender-owned message directories, per-role state, same-share temporary directory rename, SHA-256 manifest validation, one writer per role, disabled purge/membership/role transfer/multi-device claims, freeze on missing mount or channel mismatch, no substitute directory, one authoritative transport); docs/delivery.md § Migration from Desktop/comms step 1 (inventory the protocol version, channel ID, two roles, message IDs, thread references, hashes, sizes and per-role state from a read-only snapshot; report incomplete temporary directories, broken chains and duplicate IDs; keep real material out of fixtures) and step 2 (preserve original IDs, timestamps, reply links and manifest bytes); docs/retention.md § Synchronisation and recovery closing paragraph (line 57: the adapter never trims, repeat imports honour retirement records); docs/hld/16-development-backlog.md § S10 F-053.

Affected paths: new `docs/legacy-protocol.md`; new `src/legacy/mod.rs`, `src/legacy/protocol.rs` (channel.json/message.json parsing, protocol version, role set), `src/legacy/share.rs` (read-only traversal, manifest verification, ordered digest), `src/legacy/inventory.rs` (the redacted report); `src/cli.rs` (`legacy` route, `legacy inventory` parsing, the `has_session` refusal list, help text), `src/domain.rs` (new codes and exit mapping); reuse of `src/attachments.rs` (`manifest_digest`, `validate_relative_path`, `folded`) and `ipc::refuse_reparse` without changing them; tests new `tests/legacy_inventory.rs`, extensions to `tests/cli.rs`; `README.md`.

Explicitly outside: attaching, polling, publishing (F-054), importing (F-055), cutover and rollback (F-056); any write to the share; any daemon IPC command; any journal table or migration; any server route; any read of the real share or `~/Desktop` (S10-O1 default).

## Design

**Prior decisions.** S3-R1 (no environment-gated hooks); S5-R7 (the F-028 manifest digest rule is fixed and must not change); S8-R11 (fixtures, not clocks); S9-R1 (server 016 is unused and local 17 is unused at S09 close); S9-R8 (content-free records). F-053 owns no migration: local stays 16 and server stays 015; local 17, 18 and 19 belong to F-054, F-055 and F-056.

**Assumed v1 layout** (`docs/legacy-protocol.md`, binding for S10). The repository has no specification of the real protocol, so this is a documented assumption with a version, reconstructed only from docs/system.md:164 and docs/delivery.md steps 1-5. Every reader refuses an unknown `protocol_version` or an unexpected shape and never guesses.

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
    .tmp-<uuid>/            (a writer's incomplete publication)
  INFRA/ ...
```

- `channel.json`: `{"protocol_version":1,"channel_id":"<uuid>","roles":["OWNER","INFRA"],"poll_interval_ms":1000,"created_at":"<RFC3339 UTC>"}`. v1 has exactly two roles named `OWNER` and `INFRA` (docs/delivery.md step 1: "two roles"); a different version, role set or shape is refused.
- `PROTOCOL.md`: a human description. A missing file is reported as a problem, not a refusal, because the data layout is complete without it.
- `message.json`: `{"message_id","thread_id","parent_id","sender_role","recipient_role","kind","subject","requires_response","created_at","body_file":"body.txt"}`. Every ID is a lowercase 36-character UUID, because the local journal's CHECK constraints require 36 characters and docs/delivery.md step 2 requires the original IDs to be preserved. `kind` is one of the six documented kinds; `created_at` is RFC 3339 UTC with milliseconds; `subject` is at most 512 characters; `body.txt` is UTF-8 of at most 65536 bytes; `thread_id = message_id` for a root and `thread_id <> message_id` for a reply.
- `manifest.json`: `{"files":[{"name","size_bytes","sha256"}...],"manifest_digest":"<64 hex>"}`. `files` lists every file in the directory except `manifest.json` (so `message.json`, `body.txt` and the attachments) in a stable order; `manifest_digest` is the F-028 rule (index 1..n, NFC name, decimal size, hex SHA-256, NUL-separated) over that list. `attachments::manifest_digest` is reused for the attachment subset, so the journal and the share use one digest meaning.
- `state.json`: `{"processed":["<uuid>",...],"updated_at":"<RFC3339 UTC>"}` — the role's own record of processed IDs. It is advisory only: the journal, never this file, decides what is imported (docs/delivery.md step 3).
- `.lock`: the role's advisory writer lock (F-054). Inventory never creates, opens for write or locks it; it reports presence only.
- `.tmp-<uuid>`: an incomplete publication. Inventory reports it and never removes it.

**Reader discipline.** Every file is opened read-only (`OpenOptions::read(true)`, no create, no truncate). No symlink or Windows reparse point is followed (`ipc::refuse_reparse` on every role, message and file path); an absolute or `..` relative path is refused by `attachments::validate_relative_path`; no lock, temp file or directory is created. A symlinked role or message directory is reported `symlink_refused` and skipped. Reading may update atime on some filesystems, so the no-write proof compares mtime, mode, size, content digest and the entry set, not atime.

**Refusals.** `--json` is required (`json_required`, 2). A missing path or an unmounted share is retryable `legacy_share_unavailable` (4); a path that exists but is not a directory is `invalid_request` (2). A missing, unreadable or malformed `channel.json`, a wrong role set or a non-UUID channel ID is `legacy_channel_invalid` (2); an unknown `protocol_version` is the same code with `details {protocol_version, supported:[1]}`. A `--channel-id` that differs from `channel.json.channel_id` is the brief's `legacy_channel_mismatch` (2). Inside an approved agent session every `legacy` command is `operator_forbidden` (5) before any read.

**Report shape** (redacted: IDs, counts, sizes, digests, role names and share-relative paths only; never a body, subject, absolute path or attachment name):

```json
{"ok":true,"data":{
 "share":{"protocol_version":1,"channel_id":"...","roles":["OWNER","INFRA"],"poll_interval_ms":1000},
 "roles":[{"role":"OWNER","messages":3,"bytes":1234,"manifest_mismatches":0,"duplicate_ids":0,
           "broken_chains":0,"temporaries":0,
           "state":{"present":true,"processed":3,"unknown":0,"missing":false}}],
 "messages":{"count":6,"bytes":2345,"ordered_digest":"...","roots":2,"replies":4,
             "broken_chains":[{"message_id":"...","thread_id":"...","parent_id":"...",
                               "reason":"missing_parent"}]},
 "duplicates":[{"message_id":"...","roles":["OWNER","INFRA"]}],
 "manifests":[{"role":"OWNER","relative_dir":"OWNER/<id>","file_index":2,
               "reason":"digest_mismatch"}],
 "temporaries":[{"role":"OWNER","relative_dir":"OWNER/.tmp-..."}],
 "problems":[{"code":"missing_protocol_doc","role":null,"relative_path":"PROTOCOL.md"}],
 "complete":true}}
```

`ordered_digest` is SHA-256 over `(created_at, message_id, legacy manifest_digest)` in order, the same rule F-055 and F-056 use for parity. A manifest mismatch names only the file's index in the manifest and the expected/actual digest, never the attachment name.

**Exit behaviour.** A completed read exits 0 even when it reports problems: a damaged share is a successful inspection and the operator decides. Only the refusals above are non-zero; there is no `--strict` flag in S10. A mismatch the inventory reports against the real share is an external gap, not a defect (S10-O1).

**Failure and rollback.** Nothing is written, so there is nothing to roll back; a failed read leaves the share byte-identical. No schema change, so the previous binary runs unchanged.

**Platform matrix.** Linux native for the no-write proof (mode bits and a read-only chmod fixture); Windows x64 and macOS ARM64 strict cross Clippy plus content/mtime/entry-set no-write tests; native macOS and Windows path acceptance is deferred to F-065. Fixtures are synthetic shares under a temp directory; the real Desktop share is never read.

## Tests

**Acceptance demonstration.** "Reject missing mounts and mismatched channels. Produce a redacted inventory with no writes to the source." `tests/legacy_inventory.rs` builds a synthetic v1 share with two roles, a root question, an answer, a resolution, a status, a reply with a missing parent, a duplicate message ID across roles, a file whose digest does not match, a missing manifest entry, an incomplete `.tmp-*` directory, a `state.json` with one unknown ID and a missing `PROTOCOL.md`. It hashes every entry (content SHA-256, size, mtime, mode) before and after, asserts equality and no new entry, and on Unix repeats the run with every directory and file at mode 0444/0555. It asserts the protocol version, channel ID, role counts and bytes, per-role and ordered digests, the broken chain, the duplicate, the manifest mismatch, the temporary directory, the processed state and the missing-doc problem. It greps the whole output for the synthetic body and subject markers, the absolute temp path and the attachment file name and asserts none appear. Refusals: missing path (4), a file path (2), a missing or malformed `channel.json` (2), `protocol_version:2` (2 with details), a role set other than OWNER/INFRA (2), a `--channel-id` mismatch (2), missing `--json` (2) and an approved-session call (5) that reads nothing. `tests/cli.rs` covers the exact spellings, duplicate and unknown flags, missing values, the `--json` requirement and the exit mapping. `src/legacy/*` unit tests cover the digest against `attachments::manifest_digest`, a non-UUID ID, a symlinked directory, an absolute path and a `..` path. Run focused `cargo test --locked --test legacy_inventory`, strict Clippy/build on all three targets and `python3 scripts/verify.py`.

## Risks

The assumed layout is the largest risk: a real share that differs must be reported by the inventory and recorded as an external gap, never silently coerced. The reader must not open a file for write, create a lock or temp file, or follow a symlink, or the "no writes" acceptance fails. The report must stay content-free, so it carries IDs, counts, sizes, digests, role names and share-relative paths only; a manifest mismatch names an index, not an attachment name. A damaged share must be reported honestly rather than refused, so the operator can decide before attaching. Reading updates atime on some filesystems, so the test compares mtime, mode, size, digest and the entry set. No clock override and no environment hook (S3-R1, S8-R11).

## Documentation

Add `docs/legacy-protocol.md`: the assumed v1 layout above, the version field, the manifest rule, the state file, the lock and temp-directory discipline, the writer rule, the unknown-version refusal, the assumption caveat, the redaction rules and an operator runbook section (run `postquay legacy inventory --share PATH --channel-id UUID --json` against the real share once, record the reported mismatches as external gaps, and never copy real material into fixtures). Update docs/delivery.md § Migration from Desktop/comms step 1 with the exact command, the redaction rule and the "a reported mismatch is an external gap" rule. Update docs/system.md § Adapter boundary with the version refusal and the inventory's read-only guarantee. Update `README.md` with the command. Update docs/hld/16-development-backlog.md § F-053 with the acceptance evidence. Record evidence in `docs/sprints/as-built/S10/F-053.md`: the synthetic fixtures, the no-write proof, the refusal matrix, no migration added and native macOS/Windows acceptance deferred to F-065. Do not change ledger status here.

**Open decisions.**

- **Protocol version refusal.** Recommended: one `legacy_channel_invalid` (2) for a malformed `channel.json`, an unknown `protocol_version` and a wrong role set, with `details {protocol_version, supported:[1]}`; alternative: a separate `legacy_protocol_unsupported` (2), which adds a code the operator must learn for the same refusal.
- **Role set.** Recommended: exactly two roles named `OWNER` and `INFRA`, as docs/delivery.md step 1 says; the brief's "roles such as OWNER and INFRA" is wider, so the conflict is recorded here. Alternative: accept any two role names and report them, which would let a different workflow in without a version bump.
- **Inventory exit on problems.** Recommended: exit 0 with `ok:true` and a `problems` list, because inspecting a damaged share is a successful read; alternative: exit 8 on any problem, which would make the operator's first read of a real damaged share fail and hide the detail.
- **Standalone CLI versus daemon command.** Recommended: a standalone CLI read that works with the service stopped and never touches the journal, as `skills plan` does; alternative: a daemon IPC command, which would require a running service and a second reader of the share.
