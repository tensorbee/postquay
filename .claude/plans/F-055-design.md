# F-055, Idempotent history import

## Scope

S10, size M. Depends on F-047 (retirement records, eviction markers, `thread_retired` held drafts), F-053 (the assumed v1 layout and reader) and F-028 (spool, manifests, SHA-256). It delivers `postquay legacy import --share PATH --channel NAME --map OWNER=AGENT,INFRA=AGENT [--dry-run] --json`: an idempotent, incremental import of a legacy share into an isolated local channel, preserving original message, thread and parent IDs, timestamps and manifest bytes, copying attachments by digest, recording provenance (legacy channel ID, sender role, import batch), never attributing historical messages to the current device or session, reconciling per-role processed state without replaying a request because a state file is incomplete, honouring earlier retirement records, and writing no wake record, notification, claim, action or outbox row. It owns local 18 for import batches and provenance. It does not attach, poll or publish (F-054), run a cutover (F-056), contact a server, import remotely, or write to the share.

Docs: docs/delivery.md § Migration from Desktop/comms step 2 (map OWNER and INFRA to named identities; preserve sender, message ID, thread ID, timestamps, reply links and manifest bytes; associate each imported record with the original channel ID; historical identity is imported provenance; never attribute old messages to current authenticated devices) and step 3 (import into an isolated test channel with all notifications, claims and action execution disabled; synthetic data first; project approval for any real remote transfer; run an idempotent import twice and compare counts, ordered IDs, digests, attachments, unresolved questions and processed-state reconciliation; flag gaps for a human decision; never replay a historical request because a state file is incomplete); docs/retention.md § Synchronisation and recovery closing paragraph (line 57: repeat imports honour retirement records); docs/system.md § Agent attribution (immutable authorship) and § Adapter boundary (line 164); docs/removal.md § Production procedure step 8 (never resurrect deleted content); docs/hld/16-development-backlog.md § S10 F-055.

Affected paths: new `src/schema_018.sql`; `src/journal.rs` (`SCHEMA_VERSION = 18`, `V18_TABLES`, `V18_COLUMNS`, index validation); new `src/legacy/import.rs`; reuse of `src/legacy/share.rs`, `src/legacy/protocol.rs`, `src/spool.rs` (`reserve`, `stage_rows`, `sweep`) and `src/file_io.rs`; `src/service.rs` (`legacy_import` deferred dispatch, isolation checks, no wake); `src/cli.rs` (`legacy import` parsing and budget); `src/domain.rs` (codes and exits); `docs/legacy-protocol.md`; tests new `tests/legacy_import.rs`, extensions to `tests/journal_schema.rs`, `tests/cli.rs`, `tests/local_trim.rs`; `README.md`.

Explicitly outside: attaching, polling and publishing (F-054), cutover (F-056), server-side or remote import (see Open decisions), any write to the share, any change to the six message kinds or thread derivation, and any deletion of the source share.

## Design

**Prior decisions.** S3-R1 (no hooks); S4-R1 (receipts); S5-R3 (file work off the service thread); S5-R4 (spool lifetime); S5-R7 (manifest digest); S7-R1 (migration ownership); S8-R8 (placeholders stay empty); S8-R11 (fixtures, not clocks); S9-R1 (local 17 is unused at S09 close); S9-R8 (content-free). F-055 owns local 18; server stays 015; local 16 is F-051, 17 is F-054 and 19 is F-056. Local 18 is the minimum: F-055 is a sibling of F-054 (its backlog dependencies are F-047 and F-053), so it cannot reuse 17's tables, and the provenance must be durable and queryable.

**Local 18.**

```sql
CREATE TABLE legacy_import_batches (
    batch_id TEXT PRIMARY KEY CHECK(length(batch_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    legacy_channel_id TEXT NOT NULL CHECK(length(legacy_channel_id) = 36),
    share_root TEXT NOT NULL,
    role_map_json TEXT NOT NULL CHECK(length(role_map_json) BETWEEN 2 AND 4096),
    state TEXT NOT NULL CHECK(state IN ('running','complete','partial','abandoned')),
    started_at TEXT NOT NULL, finished_at TEXT,
    message_count INTEGER NOT NULL DEFAULT 0 CHECK(message_count >= 0),
    attachment_count INTEGER NOT NULL DEFAULT 0 CHECK(attachment_count >= 0),
    bytes INTEGER NOT NULL DEFAULT 0 CHECK(bytes >= 0),
    unresolved_count INTEGER NOT NULL DEFAULT 0 CHECK(unresolved_count >= 0),
    honoured_retirements INTEGER NOT NULL DEFAULT 0 CHECK(honoured_retirements >= 0),
    ordered_digest TEXT CHECK(ordered_digest IS NULL OR length(ordered_digest) = 64),
    has_more INTEGER NOT NULL DEFAULT 0 CHECK(has_more IN (0,1)),
    last_error TEXT
) STRICT;

CREATE TABLE legacy_import_messages (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    legacy_message_id TEXT NOT NULL CHECK(length(legacy_message_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    thread_id TEXT NOT NULL CHECK(length(thread_id) = 36),
    parent_id TEXT CHECK(parent_id IS NULL OR length(parent_id) = 36),
    sender_role TEXT NOT NULL CHECK(sender_role IN ('OWNER','INFRA')),
    recipient_role TEXT CHECK(recipient_role IS NULL OR recipient_role IN ('OWNER','INFRA')),
    legacy_created_at TEXT NOT NULL,
    manifest_digest TEXT CHECK(manifest_digest IS NULL OR length(manifest_digest) = 64),
    manifest_json TEXT CHECK(manifest_json IS NULL OR length(manifest_json) BETWEEN 2 AND 65536),
    batch_id TEXT NOT NULL REFERENCES legacy_import_batches(batch_id) ON DELETE RESTRICT,
    imported_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, legacy_message_id),
    FOREIGN KEY (channel_id, message_id) REFERENCES messages(channel_id, message_id) ON DELETE CASCADE
) STRICT;

CREATE INDEX legacy_import_messages_by_batch ON legacy_import_messages(batch_id);
```

A failed 18 leaves 17; `journal.rs` validates both tables, their columns and the index.

**Isolation.** The target must be a local channel (`profile_id IS NULL`, no profile binding), stopped (`desired_state='stopped'`), with no queued or uncertain outbox rows, no held draft and no `pending` legacy publish row; otherwise `legacy_not_isolated` (2) with `reason:"remote"|"running"|"pending_work"` and content-free counts. A `held` legacy publish is allowed, because a frozen adapter (F-056) cannot publish it and the delta import must run while frozen. A legacy-attached channel is allowed only while stopped: the adapter holds no role lock when stopped, so an import and a poll cannot race. The import creates missing memberships for the mapped agents (`origin='local'`) and never a binding.

**Dry run.** `--dry-run` performs the full preflight — protocol validation, every manifest and file digest, every message shape, the ordered plan, the unresolved set and the retirement set — and returns the same report with `inserted:0` and `dry_run:true`; it writes nothing: no batch row, no spool file, no membership, no event.

**Preflight.** Every refusal happens before any write: an unknown protocol version, a malformed `channel.json` or a role set other than OWNER/INFRA is F-053's `legacy_channel_invalid` (2); a `--map` that does not cover exactly OWNER and INFRA or maps both to one agent is `legacy_role_map_conflict` (2); a message ID that is not a 36-character UUID, a `thread_id`/`parent_id` inconsistent with the root rule, a kind outside the six, a `status` subject over the status-marker bound, a body that is not UTF-8 or exceeds 65536 bytes, a subject over 512 characters, a missing file or a manifest/digest mismatch is `legacy_manifest_mismatch` (8). Preflight reads every file once; the copy re-verifies each digest before staging.

**Order and idempotency.** Messages are ordered by `(created_at, message_id)` with a parent-first topological pass: a reply is emitted only after its parent, so equal timestamps cannot invert a chain. A reply whose parent is absent or unimportable is not imported; it is reported in `unresolved:[{message_id, thread_id, parent_id, reason}]` (IDs only) and counted. A later run after the parent arrives imports it. A message already present in the channel in any state, including an evicted placeholder or a `thread_retired` held row, is skipped: `INSERT OR IGNORE` on `(channel_id, message_id)` plus a pre-check that an existing row with `evicted_at IS NOT NULL` stays empty and gets no attachment rows. If an existing row has the same `message_id` but a different `manifest_digest` or `created_at`, the import refuses `legacy_conflict {reason:"content_changed"}` (6) and writes nothing; a changed legacy message under the same ID is never overwritten.

**Provenance.** For each imported message: the `messages` row with the preserved IDs, timestamp, kind, subject, body and F-028 manifest digest; `sender_agent_id`/`recipient_agent_id` mapped from the roles; `actor_agent_name = sender_role` and `actor_account_id/username/device_id/hostname/session_id = 'legacy'`; one `message_published` event at the next local sequence with IDs and kind only; one `message_attachments` row per attachment (`origin='local'`, `verification_state='verified'`) with a staged `spool_files` row; and one `legacy_import_messages` row carrying `legacy_message_id`, `sender_role`, `recipient_role`, `legacy_created_at`, `manifest_digest` (the legacy digest over every file except `manifest.json`, preserved verbatim), `manifest_json` (the exact legacy manifest bytes, bounded 64 KiB), `batch_id` and `imported_at`. `messages.manifest_digest` is the F-028 digest over the attachment subset, so a local and an imported message share one meaning; the exact legacy manifest bytes live in `manifest_json`, which is what "preserve manifest bytes" means here. Because the local inbox joins `messages` to `message_published` events and orders by sequence (src/messages.rs), every imported message must have its event or it would be invisible.

**Batches and crash resume.** If there is nothing to insert, the run writes nothing at all: no batch row, `inserted:0`, `complete:true`, the existing ordered digest. Otherwise one short transaction inserts a `legacy_import_batches` row `running`; the import then processes chunks of at most 50 messages or 64 MiB: reserve spool rows, copy bytes on the file pool, verify, then one `BEGIN IMMEDIATE` transaction per chunk that stages the spool rows, inserts the messages, events, attachments and provenance rows, and assigns consecutive local sequences in order. A crash leaves the batch `running` and at most one chunk uncommitted; the next run marks every `running` batch `abandoned` (one short write), skips already-imported IDs and continues. A run is bounded to 500 messages or 256 MiB and reports `has_more`; the operator re-runs until `has_more:false`. The batch ends `complete` when every eligible message is imported, `partial` when any message is unresolved or `has_more` is true, with content-free counts and the ordered digest.

**Processed state.** Each role's `state.json` is read but never trusted as the source of truth: the report includes `state:{present,processed,unknown,missing}` per role and a `state_incomplete` problem when the file lists fewer IDs than the role's messages. The import still imports every eligible message, so an incomplete state file can never cause a request to be replayed (docs/delivery.md step 3). A processed ID that matches no message is reported, never invented. The import never writes `state.json`; the import channel is not a legacy writer role.

**Retirements.** A message whose local row has `evicted_at` set (a local trim, an attachment trim or a server retirement) is honoured: the row stays a placeholder, no attachment is re-created, no body or subject is restored, and it counts in `honoured_retirements` (docs/retention.md:57). A thread with a `thread_retired` held draft stays held. The import never clears an eviction marker and never rehydrates content.

**No side effects.** The import writes no `wake_records`, no `wake_settings`, no outbox row, no claim, no held draft and no action; it never calls `wake::record_delivery` or `request_wake`; the channel stays stopped; no notification is emitted. It writes no event other than `message_published` and makes no server call. The report carries IDs, counts, digests, role names and share-relative paths only, never a body, subject, attachment name or absolute path.

**Report shape.**

```json
{"channel":"migration","channel_id":"...","legacy_channel_id":"...","batch_id":null,
 "dry_run":false,"inserted":10,"skipped":0,
 "unresolved":[{"message_id":"...","thread_id":"...","parent_id":"...","reason":"missing_parent"}],
 "honoured_retirements":0,
 "counts":{"messages":10,"attachments":2,"bytes":1234,"roots":3,"replies":7,"unresolved_threads":1},
 "ordered_digest":"...","state":[{"role":"OWNER","present":true,"processed":5,"unknown":0,"missing":false}],
 "has_more":false,"complete":true}
```

`ordered_digest` is SHA-256 over `(created_at, message_id, legacy manifest digest)` in order — the same rule F-053's inventory uses — taking the legacy digest stored in `legacy_import_messages.manifest_digest`, so F-056's parity compares the same value on both sides.

**Errors and exits.** `legacy_share_unavailable` (4), `legacy_channel_invalid` (2), `legacy_manifest_mismatch` (8), `legacy_role_map_conflict` (2), `legacy_not_isolated` (2), `legacy_conflict` (6), `unknown_channel` (3), `operator_forbidden` (5), `json_required` (2), `invalid_request` (2).

**Failure and rollback.** A failed 18 leaves 17. An import is idempotent and resumable; a crash never duplicates a message because the primary key and the pre-check skip existing rows. No share write, so the source is byte-identical. The imported channel is disposable and isolated; removing it is an explicit operator action outside this story. A newer schema refuses a downgrade, so a rollback to the previous binary requires the pre-import journal copy.

**Platform matrix.** Linux native for the import fixtures; Windows x64 and macOS ARM64 strict cross Clippy; native acceptance is deferred to F-065. Synthetic shares under a temp directory only; no real share.

## Tests

**Acceptance demonstration.** "Import fixtures twice and compare hashes and unresolved threads. No historical side effect is replayed." `tests/legacy_import.rs`: a synthetic share with two roles, 10 messages (3 roots, 7 replies, one resolution, one status), two attachments, one broken chain and a `state.json` with an unknown ID. Import once (10 inserted, 2 attachments, ordered digest X), import again (0 inserted, no new batch row, same ordered digest, same attachment set, same unresolved thread); assert the message count, ordered IDs, timestamps, manifest digests, attachment digests and `unresolved` are identical and the journal's messages/attachments/batches are unchanged. Assert provenance rows carry the legacy channel ID, sender role and batch; actor columns are `OWNER`/`INFRA` and `legacy`, never the current device or session; zero `wake_records`, zero outbox rows, zero claims, the channel still stopped. `--dry-run` writes nothing (counts and file set unchanged). Retirement: pre-evict one message and one attachment with a local trim, then import; the placeholder stays empty, no attachment rows are re-created and `honoured_retirements` counts it. Content conflict: change a body under the same ID; re-import refuses `legacy_conflict {reason:"content_changed"}` (6). Isolation: a profile channel, a running channel and a channel with a held draft each refuse `legacy_not_isolated` (2) with the right reason; a frozen channel with a `held` legacy publish imports, proving the delta path. Role map: missing INFRA, or both roles to one agent, refuses `legacy_role_map_conflict` (2). Broken chain: the reply is skipped and reported; add the parent to the share; re-import imports only it. Processed state: an incomplete `state.json` does not cause a replay; the import still imports all eligible messages and the second run writes nothing. `tests/journal_schema.rs` proves 17→18, the tables and index, and a failed 18 leaves 17. `tests/cli.rs` covers the exact spellings, `--dry-run`, `--json` and the exit mapping. `tests/local_trim.rs` covers retirement honouring. Run focused `cargo test --locked`, strict Clippy/build on all three targets and `python3 scripts/verify.py`.

## Risks

Idempotency depends on the preserved `message_id` primary key and the pre-check, so a changed legacy message under the same ID must fail closed rather than overwrite. The ordered insert must put every root before its replies or the local foreign keys reject the row; unresolved parents are reported and skipped, never invented. The local inbox reads messages through `message_published` events, so an imported message without its event would be invisible; every import writes one event at the next local sequence. Attachments must be copied and verified before the chunk transaction stages them, and a crash must leave only unreferenced spool rows for the sweep. Retirement records must be honoured or a repeat import would resurrect content the operator already removed (docs/retention.md:57). The import must never write a wake record, notification, outbox row or claim, and must never attribute an old message to the current device or session. A batch that finds nothing new must write nothing, so the "second run inserts nothing" acceptance is provable. No clock override and no environment hook (S3-R1, S8-R11).

## Documentation

Update `docs/legacy-protocol.md` with the import rules: the preserved IDs and timestamps, the manifest-byte rule, the ordered import, the unresolved-parent rule, the batch/chunk model, the provenance columns and the no-wake/no-notification rule. Update docs/delivery.md § Migration from Desktop/comms steps 2 and 3 with the exact command, the isolation checks, the idempotency guarantees, the processed-state rule and the retirement rule. Update docs/system.md § Agent attribution with the imported-provenance rule (`actor_agent_name = sender_role`, `actor_* = legacy`, never the current device or session). Update docs/retention.md § Synchronisation and recovery closing paragraph with the exact repeat-import behaviour (an evicted placeholder is never rehydrated). Update docs/removal.md § Production procedure step 8 with "an import never resurrects deleted content". Update `README.md` with the command. Update docs/hld/16-development-backlog.md § F-055 with the acceptance evidence. Record evidence in `docs/sprints/as-built/S10/F-055.md`: local 18, the double-import comparison, the provenance and no-side-effect proofs, the retirement honouring, no server migration and native macOS/Windows acceptance deferred to F-065. Do not change ledger status here.

**Open decisions.**

- **Import target.** Recommended: allow the same local channel the adapter will use (F-054), provided it is stopped and isolated, so the cutover target holds the history and F-056 needs one channel; alternative: a dedicated import-only channel, which would require F-056 to reconcile two channels and duplicate the delta.
- **Channel creation.** Recommended: require an existing local channel and refuse `unknown_channel` (3); the operator creates it with `channel create`, which makes "isolated" explicit and keeps `--dry-run` from creating anything. Alternative: create the channel on the first non-dry run, which makes a typo create a channel.
- **Role map distinctness.** Recommended: require two distinct local agent names, because docs/delivery.md step 2 says to map OWNER and INFRA to named identities; the brief's example `--map OWNER=agent,INFRA=agent` maps both to one agent, which would make an imported question self-addressed and unanswerable, so the conflict is recorded here. Alternative: allow one agent and synthesise a second name, which invents an identity the operator did not choose.
- **Unresolved parents.** Recommended: skip and report the reply, import the rest and re-import it when the parent arrives; alternative: refuse the whole batch, which would block a legitimate delta where a parent arrives later.
- **Import bound.** Recommended: a bounded synchronous run (500 messages or 256 MiB) with `has_more`, re-run until false; alternative: an unbounded synchronous run that can exceed the 80 s IPC budget, or a durable job with its own state machine, which duplicates F-056's machinery.
- **`--dry-run` depth.** Recommended: the full preflight including every digest, writing nothing, so the operator sees exactly what a real run would do; alternative: a counts-only report, which would not detect a corrupt share before a real run.
- **Remote/server import.** Recommended: out of S10; docs/delivery.md step 3 requires project approval for any real remote transfer, and S10's exit is a local rehearsal with the source share intact. Alternative: a server-side import route, which would need a server migration, a new authority model and a real remote transfer this sprint cannot authorise.
