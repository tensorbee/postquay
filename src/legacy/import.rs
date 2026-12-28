//! Idempotent legacy history import (F-055).
//!
//! The import reads the source share only: every file is opened read-only and
//! nothing in the share is created, locked, renamed or written (S10-R3). It
//! preserves original message, thread and parent IDs, timestamps, kind and the
//! legacy manifest bytes; attribution is legacy provenance, never this device
//! or session (S10-R5). A message whose parent is absent is skipped and
//! reported, never imported orphaned. A repeated run inserts nothing and a
//! changed message under the same ID is a conflict, never an overwrite
//! (S10-R6). The module performs the full preflight (every manifest and file
//! digest) before any write; the service reserves spool rows, copies bytes on
//! the file pool and commits one bounded chunk at a time.

use crate::attachments::{self, ManifestEntry};
use crate::contract::BODY_BYTES;
use crate::domain::ErrorBody;
use crate::file_io::SourceInfo;
use crate::legacy::adapter::{self, ROLE_INFRA, ROLE_OWNER, RoleMap};
use crate::legacy::protocol::{self, Manifest};
use crate::legacy::share::{self, MAX_CHANNEL_BYTES, MAX_MANIFEST_BYTES, MAX_STATE_BYTES};
use crate::spool;
use crate::threads;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

/// The documented bound of one import run (S10-R2).
pub const MAX_RUN_MESSAGES: usize = 500;
pub const MAX_RUN_BYTES: u64 = 256 * 1024 * 1024;
/// One commit chunk. The journal transaction never spans a copy.
pub const CHUNK_MESSAGES: usize = 50;
pub const CHUNK_BYTES: u64 = 64 * 1024 * 1024;
/// The stored manifest bytes are bounded by the schema CHECK.
pub const MAX_MANIFEST_JSON: usize = 65_536;
const HASH_CHUNK: usize = 64 * 1024;

/// One verified attachment ready to be copied by the file pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedAttachment {
    pub index: u32,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub source: SourceInfo,
}

/// One verified legacy message ready for import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedMessage {
    pub message_id: String,
    pub thread_id: String,
    pub parent_id: Option<String>,
    pub sender_role: String,
    pub recipient_role: String,
    pub kind: String,
    pub subject: String,
    pub body: String,
    pub requires_response: bool,
    pub created_at: String,
    /// The legacy digest over every manifest entry except `manifest.json`.
    pub legacy_manifest_digest: String,
    /// The exact legacy manifest bytes, bounded 64 KiB.
    pub manifest_json: String,
    /// The F-028 digest over the attachment subset only.
    pub attachment_manifest_digest: Option<String>,
    pub attachments: Vec<PlannedAttachment>,
    /// The sum of every manifest entry size for this message.
    pub bytes: u64,
}

/// The read-only filesystem scan of one legacy share. It opens every file
/// read-only and never creates, locks, renames or writes anything in the share
/// (S10-R3). The service runs this expensive part on a worker thread so the
/// daemon keeps answering other requests (S5-R3).
#[derive(Clone, Debug)]
pub struct ShareScan {
    pub share_root: PathBuf,
    pub legacy_channel_id: String,
    /// Verified messages keyed by ID, each attributed to its sender role.
    pub scanned: HashMap<String, PlannedMessage>,
    /// The verified message IDs per role directory.
    pub role_ids: HashMap<&'static str, HashSet<String>>,
    /// Non-UTF-8 entry counts per role directory. Such entries are never read;
    /// the count is reported so it cannot silently shorten a total (S10-R6).
    pub invalid_names: BTreeMap<&'static str, usize>,
    pub states: Vec<StateReport>,
}

/// One skipped reply and its content-free reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unresolved {
    pub message_id: String,
    pub thread_id: String,
    pub parent_id: Option<String>,
    pub reason: &'static str,
}

/// One role's processed-state reconciliation report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateReport {
    pub role: &'static str,
    pub present: bool,
    pub processed: usize,
    pub unknown: usize,
    pub missing: bool,
}

/// One content-free state problem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportProblem {
    pub code: &'static str,
    pub role: Option<&'static str>,
    /// A count for an aggregated problem (non-UTF-8 names).
    pub count: Option<usize>,
}

/// One cumulative ordered-digest entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CumulativeEntry {
    pub created_at: String,
    pub message_id: String,
    pub thread_id: String,
    pub manifest_digest: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub messages: usize,
    pub attachments: usize,
    pub bytes: u64,
    pub roots: usize,
    pub replies: usize,
    pub unresolved_threads: usize,
}

/// The complete read-only preflight. Nothing here writes the journal or share.
#[derive(Clone, Debug)]
pub struct ImportPlan {
    pub channel_id: String,
    pub channel: String,
    pub legacy_channel_id: String,
    pub share_root: PathBuf,
    pub role_map: RoleMap,
    /// The bounded parent-first set this run would insert.
    pub new_messages: Vec<PlannedMessage>,
    /// Verified share messages already present in the channel.
    pub skipped: usize,
    /// Present rows with an eviction marker: never rehydrated.
    pub honoured_retirements: usize,
    pub unresolved: Vec<Unresolved>,
    pub states: Vec<StateReport>,
    pub problems: Vec<ImportProblem>,
    pub has_more: bool,
    pub ordered_digest: String,
    pub counts: Counts,
}

impl ImportPlan {
    /// The report shape shared by a dry run, a no-op run and a committed run.
    pub fn report(
        &self,
        dry_run: bool,
        batch_id: Option<&str>,
        inserted: usize,
        skipped_extra: usize,
        honoured_extra: usize,
    ) -> Value {
        json!({
            "channel": self.channel,
            "channel_id": self.channel_id,
            "legacy_channel_id": self.legacy_channel_id,
            "batch_id": batch_id,
            "dry_run": dry_run,
            "inserted": inserted,
            "skipped": self.skipped + skipped_extra,
            "unresolved": self.unresolved.iter().map(|entry| json!({
                "message_id": entry.message_id,
                "thread_id": entry.thread_id,
                "parent_id": entry.parent_id,
                "reason": entry.reason,
            })).collect::<Vec<_>>(),
            "honoured_retirements": self.honoured_retirements + honoured_extra,
            "counts": {
                "messages": self.counts.messages,
                "attachments": self.counts.attachments,
                "bytes": self.counts.bytes,
                "roots": self.counts.roots,
                "replies": self.counts.replies,
                "unresolved_threads": self.counts.unresolved_threads,
            },
            "ordered_digest": self.ordered_digest,
            "state": self.states.iter().map(|entry| json!({
                "role": entry.role,
                "present": entry.present,
                "processed": entry.processed,
                "unknown": entry.unknown,
                "missing": entry.missing,
            })).collect::<Vec<_>>(),
            "problems": self.problems.iter().map(|problem| {
                let mut row = json!({
                    "code": problem.code,
                    "role": problem.role,
                });
                if let Some(count) = problem.count {
                    row["count"] = json!(count);
                }
                row
            }).collect::<Vec<_>>(),
            "has_more": self.has_more,
            "complete": !self.has_more,
        })
    }
}

/// The outcome of one committed chunk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkResult {
    pub inserted: usize,
    pub attachments: usize,
    pub bytes: u64,
    pub skipped: usize,
    pub honoured: usize,
    /// Reserved rows for messages that were already present; the caller
    /// releases them on the file pool after the transaction commits.
    pub release_spool_ids: Vec<String>,
    /// The channel stopped being importable between chunks (started, attached
    /// to a running adapter or a lifecycle job began). Nothing was written; the
    /// caller releases the reserved rows and ends the batch `partial`.
    pub stopped: bool,
}

/// Mark every interrupted batch `abandoned` at service start. One short write;
/// a crash resumes on the next run by skipping the already-committed IDs.
pub fn abandon_running_batches(connection: &Connection) -> Result<usize, ErrorBody> {
    connection
        .execute(
            "UPDATE legacy_import_batches
             SET state = 'abandoned',
                 finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 last_error = 'interrupted'
             WHERE state = 'running'",
            [],
        )
        .map_err(|_| journal_error())
}

/// True while another import is committing for this channel.
pub fn running_batch(connection: &Connection, channel_id: &str) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM legacy_import_batches
             WHERE channel_id = ?1 AND state = 'running')",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

/// Insert one `running` batch row before the first chunk.
pub fn insert_batch(
    connection: &Connection,
    plan: &ImportPlan,
    batch_id: &str,
) -> Result<(), ErrorBody> {
    // One that could not write its end must not keep this channel closed.
    crate::retention::abandon_interrupted_trims(connection)?;
    connection
        .execute(
            "INSERT INTO legacy_import_batches
             (batch_id, channel_id, legacy_channel_id, share_root, role_map_json,
              state, started_at, has_more)
             VALUES (?1, ?2, ?3, ?4, ?5, 'running',
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?6)",
            params![
                batch_id,
                &plan.channel_id,
                &plan.legacy_channel_id,
                plan.share_root.display().to_string(),
                plan.role_map.to_json(),
                plan.has_more as i64,
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Finish one batch with content-free counts and the cumulative digest.
#[allow(clippy::too_many_arguments)]
pub fn finish_batch(
    connection: &Connection,
    batch_id: &str,
    state: &str,
    inserted: usize,
    attachments: usize,
    bytes: u64,
    unresolved: usize,
    honoured: usize,
    ordered_digest: &str,
    has_more: bool,
    last_error: Option<&str>,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE legacy_import_batches
             SET state = ?2, finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 message_count = ?3, attachment_count = ?4, bytes = ?5,
                 unresolved_count = ?6, honoured_retirements = ?7,
                 ordered_digest = ?8, has_more = ?9, last_error = ?10
             WHERE batch_id = ?1",
            params![
                batch_id,
                state,
                inserted as i64,
                attachments as i64,
                bytes as i64,
                unresolved as i64,
                honoured as i64,
                ordered_digest,
                has_more as i64,
                last_error,
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Every legacy digest already recorded for one message, from the import
/// provenance, a live F-054 ingest or a published local message whose digest is
/// recomputed from the journal. Empty when no legacy provenance exists.
fn known_legacy_digests(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    role_map: &RoleMap,
) -> Result<Vec<String>, ErrorBody> {
    let mut digests = Vec::new();
    if let Some(digest) = connection
        .query_row(
            "SELECT manifest_digest FROM legacy_import_messages
             WHERE channel_id = ?1 AND legacy_message_id = ?2",
            params![channel_id, message_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|_| journal_error())?
        .flatten()
    {
        digests.push(digest);
    }
    if let Some(digest) = connection
        .query_row(
            "SELECT manifest_digest FROM legacy_ingest
             WHERE channel_id = ?1 AND legacy_message_id = ?2",
            params![channel_id, message_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|_| journal_error())?
        .flatten()
        && !digests.iter().any(|known| known == &digest)
    {
        digests.push(digest);
    }
    let published: i64 = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM legacy_publish
             WHERE channel_id = ?1 AND message_id = ?2 AND state = 'published')",
            params![channel_id, message_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if published != 0
        && let Some(digest) =
            adapter::published_manifest_digest(connection, channel_id, message_id, role_map)?
        && !digests.iter().any(|known| known == &digest)
    {
        digests.push(digest);
    }
    Ok(digests)
}

/// True when the channel is still a stopped local channel with no running
/// legacy adapter and no local lifecycle job in progress. An attached but
/// stopped channel is importable (the plan allows the frozen cutover target);
/// only a running adapter can race the import.
fn channel_is_importable(connection: &Connection, channel_id: &str) -> Result<bool, ErrorBody> {
    let row: Option<(String, Option<String>, Option<String>)> = connection
        .query_row(
            "SELECT desired_state, profile_id, remote_channel_id
             FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let Some((desired, profile_id, remote_channel_id)) = row else {
        return Ok(false);
    };
    if desired != "stopped" || profile_id.is_some() || remote_channel_id.is_some() {
        return Ok(false);
    }
    let active_trim: i64 = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM local_trims
             WHERE channel_id = ?1 AND state IN ('pending','rows_done','files_done'))",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if active_trim != 0 {
        return Ok(false);
    }
    let running_adapter: i64 = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM legacy_attachments
             WHERE channel_id = ?1 AND state = 'running')",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    Ok(running_adapter == 0)
}

/// Commit one parent-first chunk in one `BEGIN IMMEDIATE` transaction. The
/// caller has reserved `spool_ids` and copied and verified every byte on the
/// file pool. A message already present is skipped (never overwritten); a
/// changed message under the same ID is a conflict and rolls the chunk back.
pub fn commit_chunk(
    connection: &mut Connection,
    batch_id: &str,
    channel_id: &str,
    role_map: &RoleMap,
    messages: &[PlannedMessage],
    spool_ids: &[Vec<String>],
) -> Result<ChunkResult, ErrorBody> {
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    // Re-check the isolation invariant inside the write transaction: another
    // request may have started the channel, attached a running adapter or begun
    // a local lifecycle job between chunks. Nothing is written in that case; the
    // caller releases the reserved rows and ends the batch `partial`.
    if !channel_is_importable(&transaction, channel_id)? {
        return Ok(ChunkResult {
            stopped: true,
            ..ChunkResult::default()
        });
    }
    adapter::ensure_role_memberships(&transaction, channel_id, role_map)?;
    let generation: i64 = transaction
        .query_row(
            "SELECT generation FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?
        .ok_or_else(|| ErrorBody::new("unknown_channel", false, "The channel does not exist."))?;
    let mut sequence: i64 = transaction
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM events WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let mut result = ChunkResult::default();
    for (message, ids) in messages.iter().zip(spool_ids.iter()) {
        let existing: Option<(String, Option<String>)> = transaction
            .query_row(
                "SELECT created_at, evicted_at FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, &message.message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| journal_error())?;
        if let Some((created_at, evicted_at)) = existing {
            if evicted_at.is_some() {
                // A retired placeholder stays empty; no body, subject or
                // attachment is restored and no new attachment row is written.
                result.honoured += 1;
                result.release_spool_ids.extend(ids.iter().cloned());
                continue;
            }
            let known =
                known_legacy_digests(&transaction, channel_id, &message.message_id, role_map)?;
            if known.is_empty()
                || known
                    .iter()
                    .any(|digest| digest != &message.legacy_manifest_digest)
                || created_at != message.created_at
            {
                return Err(ErrorBody::legacy_conflict("content_changed"));
            }
            result.skipped += 1;
            result.release_spool_ids.extend(ids.iter().cloned());
            continue;
        }
        if !ids.is_empty() {
            let entries: Vec<ManifestEntry> = message
                .attachments
                .iter()
                .zip(ids.iter())
                .map(|(attachment, spool_id)| {
                    ManifestEntry::new(
                        spool_id.clone(),
                        attachment.index,
                        attachment.name.clone(),
                        attachment.size_bytes,
                        attachment.sha256.clone(),
                    )
                })
                .collect();
            if entries.len() != message.attachments.len() {
                return Err(journal_error());
            }
            spool::stage_rows(&transaction, &entries, channel_id, None)
                .map_err(|_| journal_error())?;
        }
        let sender_name = role_map
            .agent_for(&message.sender_role)
            .ok_or_else(ErrorBody::legacy_role_map_conflict)?;
        let recipient_name = role_map
            .agent_for(&message.recipient_role)
            .ok_or_else(ErrorBody::legacy_role_map_conflict)?;
        let sender_agent_id = adapter::ensure_membership(&transaction, channel_id, sender_name)?;
        let recipient_agent_id =
            adapter::ensure_membership(&transaction, channel_id, recipient_name)?;
        transaction
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body,
                  manifest_digest, actor_agent_name, actor_account_id, actor_username,
                  actor_device_id, actor_hostname, actor_session_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                         ?12, 'legacy', 'legacy', 'legacy', 'legacy', 'legacy', ?13)",
                params![
                    channel_id,
                    &message.message_id,
                    &message.thread_id,
                    message.parent_id,
                    &sender_agent_id,
                    &recipient_agent_id,
                    &message.kind,
                    message.requires_response as i64,
                    &message.subject,
                    &message.body,
                    message.attachment_manifest_digest,
                    &message.sender_role,
                    &message.created_at,
                ],
            )
            .map_err(|_| journal_error())?;
        let payload = json!({
            "message_id": message.message_id,
            "thread_id": message.thread_id,
            "parent_id": message.parent_id,
            "kind": message.kind,
        })
        .to_string();
        transaction
            .execute(
                "INSERT INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, ?2, ?3, 'message_published', ?4, ?5,
                         strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?6)",
                params![
                    channel_id,
                    sequence,
                    Uuid::new_v4().to_string(),
                    &sender_agent_id,
                    generation,
                    payload,
                ],
            )
            .map_err(|_| journal_error())?;
        sequence += 1;
        for (attachment, spool_id) in message.attachments.iter().zip(ids.iter()) {
            transaction
                .execute(
                    "INSERT INTO message_attachments
                     (channel_id, message_id, attachment_index, origin, name, size_bytes,
                      sha256, spool_id, blob_id, cache_path, verification_state, error,
                      verified_at, created_at)
                     VALUES (?1, ?2, ?3, 'local', ?4, ?5, ?6, ?7, NULL, NULL,
                             'verified', NULL,
                             strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                             strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                    params![
                        channel_id,
                        &message.message_id,
                        attachment.index as i64,
                        &attachment.name,
                        attachment.size_bytes as i64,
                        &attachment.sha256,
                        spool_id,
                    ],
                )
                .map_err(|_| journal_error())?;
        }
        transaction
            .execute(
                "INSERT INTO legacy_import_messages
                 (channel_id, legacy_message_id, message_id, thread_id, parent_id,
                  sender_role, recipient_role, legacy_created_at, manifest_digest,
                  manifest_json, batch_id, imported_at)
                 VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                         strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
                params![
                    channel_id,
                    &message.message_id,
                    &message.thread_id,
                    message.parent_id,
                    &message.sender_role,
                    &message.recipient_role,
                    &message.created_at,
                    &message.legacy_manifest_digest,
                    &message.manifest_json,
                    batch_id,
                ],
            )
            .map_err(|_| journal_error())?;
        result.inserted += 1;
        result.attachments += message.attachments.len();
        result.bytes = result.bytes.saturating_add(message.bytes);
    }
    transaction
        .execute(
            "UPDATE legacy_import_batches
             SET message_count = message_count + ?2,
                 attachment_count = attachment_count + ?3,
                 bytes = bytes + ?4,
                 honoured_retirements = honoured_retirements + ?5
             WHERE batch_id = ?1",
            params![
                batch_id,
                result.inserted as i64,
                result.attachments as i64,
                result.bytes as i64,
                result.honoured as i64,
            ],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;
    Ok(result)
}

/// Scan the whole share read-only. This is the expensive filesystem part; the
/// service runs it on a worker thread so the daemon keeps answering other
/// requests (S5-R3). Nothing here writes the journal or the share.
pub fn scan_share(share: &Path) -> Result<ShareScan, ErrorBody> {
    let share_root = canonical_share(share)?;
    let channel_json = read_channel(&share_root)?;
    let mut scanned: HashMap<String, PlannedMessage> = HashMap::new();
    let mut role_ids: HashMap<&'static str, HashSet<String>> = HashMap::new();
    let mut invalid_names: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut states = Vec::new();
    for role in protocol::SUPPORTED_ROLES {
        let role_dir = role_dir(&share_root, role)?;
        let listing =
            share::list_dir(&role_dir).map_err(|_| ErrorBody::legacy_manifest_mismatch())?;
        if listing.invalid > 0 {
            invalid_names.insert(role, listing.invalid);
        }
        let mut ids = HashSet::new();
        for name in &listing.names {
            if name == ".lock" || name == "state.json" || share::is_temporary(name) {
                continue;
            }
            let message = scan_message(&role_dir, role, name)?;
            if scanned.contains_key(&message.message_id) {
                // The same ID in two role directories cannot be attributed
                // honestly; refuse rather than invent a provenance.
                return Err(ErrorBody::legacy_manifest_mismatch());
            }
            ids.insert(message.message_id.clone());
            scanned.insert(message.message_id.clone(), message);
        }
        let state = read_state(&role_dir, role, &ids)?;
        states.push(state);
        role_ids.insert(role, ids);
    }
    Ok(ShareScan {
        share_root,
        legacy_channel_id: channel_json.channel_id,
        scanned,
        role_ids,
        invalid_names,
        states,
    })
}

/// Where a message stands in its conversation.
pub(super) struct Place<'a> {
    pub created_at: &'a str,
    pub message_id: &'a str,
    pub parent_id: Option<&'a str>,
    pub thread_id: &'a str,
}

/// The messages in order, each after its parent and the first of its thread,
/// otherwise the oldest first. Then those that wait for one that is not there,
/// and every ID that is known or in order. One pass, however many have to wait.
pub(super) fn parents_first<T>(
    messages: Vec<T>,
    mut available: HashSet<String>,
    place: impl Fn(&T) -> Place<'_>,
) -> (Vec<T>, Vec<T>, HashSet<String>) {
    type Key = (String, String);
    let needs = |message: &T, available: &HashSet<String>| -> Option<String> {
        let place = place(message);
        let thread = (place.thread_id != place.message_id).then_some(place.thread_id);
        [place.parent_id, thread]
            .into_iter()
            .flatten()
            .find(|id| !available.contains(*id))
            .map(str::to_owned)
    };
    let mut pending: BTreeMap<Key, T> = BTreeMap::new();
    for message in messages {
        let at = place(&message);
        let key = (at.created_at.to_owned(), at.message_id.to_owned());
        pending.insert(key, message);
    }
    let mut ready: BTreeSet<Key> = BTreeSet::new();
    let mut waiting: HashMap<String, Vec<Key>> = HashMap::new();
    for (key, message) in &pending {
        match needs(message, &available) {
            Some(id) => waiting.entry(id).or_default().push(key.clone()),
            None => drop(ready.insert(key.clone())),
        }
    }
    let mut ordered = Vec::new();
    while let Some(key) = ready.pop_first() {
        let Some(message) = pending.remove(&key) else {
            continue;
        };
        let (_, message_id) = key;
        available.insert(message_id.clone());
        ordered.push(message);
        for key in waiting.remove(&message_id).unwrap_or_default() {
            match needs(&pending[&key], &available) {
                Some(id) => waiting.entry(id).or_default().push(key),
                None => drop(ready.insert(key)),
            }
        }
    }
    (ordered, pending.into_values().collect(), available)
}

/// Build the complete import plan from a verified scan and the journal. Only
/// short journal reads and pure computation run here; the caller runs it on the
/// service thread after the scan finished on a worker. Every refusal happens
/// before any write; a conflict is reported as `legacy_conflict`.
pub fn build_plan(
    connection: &Connection,
    scan: ShareScan,
    channel_id: &str,
    channel: &str,
    role_map: &RoleMap,
) -> Result<ImportPlan, ErrorBody> {
    let ShareScan {
        share_root,
        legacy_channel_id,
        scanned,
        role_ids,
        invalid_names,
        states,
    } = scan;
    let existing = existing_messages(connection, channel_id, role_map)?;
    let provenance = provenance_entries(connection, channel_id)?;

    let mut skipped = 0usize;
    let mut honoured = 0usize;
    let mut candidates: Vec<PlannedMessage> = Vec::new();
    let mut cumulative: BTreeMap<String, CumulativeEntry> = BTreeMap::new();
    for (message_id, entry) in &provenance {
        cumulative.insert(message_id.clone(), entry.clone());
    }
    for message in scanned.values() {
        if let Some(existing) = existing.get(&message.message_id) {
            if existing.evicted {
                honoured += 1;
                let digest = existing
                    .legacy_digests
                    .first()
                    .cloned()
                    .unwrap_or_else(|| message.legacy_manifest_digest.clone());
                cumulative.insert(
                    message.message_id.clone(),
                    CumulativeEntry {
                        created_at: existing.created_at.clone(),
                        message_id: message.message_id.clone(),
                        thread_id: existing.thread_id.clone(),
                        manifest_digest: digest,
                    },
                );
                continue;
            }
            if existing.legacy_digests.is_empty()
                || existing
                    .legacy_digests
                    .iter()
                    .any(|digest| digest != &message.legacy_manifest_digest)
            {
                return Err(ErrorBody::legacy_conflict("content_changed"));
            }
            if existing.created_at != message.created_at {
                return Err(ErrorBody::legacy_conflict("content_changed"));
            }
            skipped += 1;
            cumulative.insert(
                message.message_id.clone(),
                CumulativeEntry {
                    created_at: existing.created_at.clone(),
                    message_id: message.message_id.clone(),
                    thread_id: existing.thread_id.clone(),
                    manifest_digest: message.legacy_manifest_digest.clone(),
                },
            );
            continue;
        }
        candidates.push(message.clone());
    }

    // Kahn's parent-first pass over the absent messages. An existing row (even
    // an evicted placeholder) and a message selected earlier in this run are
    // available as a parent or thread root.
    let known: HashSet<String> = existing.keys().cloned().collect();
    let (ordered, left, available) = parents_first(candidates, known, |message| Place {
        created_at: &message.created_at,
        message_id: &message.message_id,
        parent_id: message.parent_id.as_deref(),
        thread_id: &message.thread_id,
    });
    let mut unresolved: Vec<Unresolved> = left
        .into_iter()
        .map(|message| {
            let reason = if message
                .parent_id
                .as_deref()
                .map(|parent| !available.contains(parent))
                .unwrap_or(false)
            {
                "missing_parent"
            } else if message.thread_id != message.message_id
                && !available.contains(message.thread_id.as_str())
            {
                "missing_thread"
            } else {
                "missing_parent"
            };
            Unresolved {
                message_id: message.message_id,
                thread_id: message.thread_id,
                parent_id: message.parent_id,
                reason,
            }
        })
        .collect();
    unresolved.sort_by(|left, right| left.message_id.cmp(&right.message_id));

    // Bound the run. A single message can be up to the F-028 per-message bound
    // of 512 MiB, so it may exceed the 256 MiB run budget; it is still imported
    // alone (a chunk may hold one oversized message) and the run reports
    // `has_more` when anything is left.
    let mut new_messages = Vec::new();
    let mut run_bytes = 0u64;
    let mut has_more = false;
    for message in ordered {
        if new_messages.len() >= MAX_RUN_MESSAGES {
            has_more = true;
            break;
        }
        if !new_messages.is_empty() && run_bytes.saturating_add(message.bytes) > MAX_RUN_BYTES {
            has_more = true;
            break;
        }
        run_bytes = run_bytes.saturating_add(message.bytes);
        new_messages.push(message);
    }

    // Cumulative set = recorded provenance plus the bounded new set. A
    // provenance row for a message no longer in the share still counts.
    for message in &new_messages {
        cumulative.insert(
            message.message_id.clone(),
            CumulativeEntry {
                created_at: message.created_at.clone(),
                message_id: message.message_id.clone(),
                thread_id: message.thread_id.clone(),
                manifest_digest: message.legacy_manifest_digest.clone(),
            },
        );
    }

    let mut cumulative_entries: Vec<CumulativeEntry> = cumulative.into_values().collect();
    cumulative_entries.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.message_id.cmp(&right.message_id))
    });
    let records: Vec<(String, String, String)> = cumulative_entries
        .iter()
        .map(|entry| {
            (
                entry.created_at.clone(),
                entry.message_id.clone(),
                entry.manifest_digest.clone(),
            )
        })
        .collect();
    let ordered_digest = share::ordered_digest(&records);

    let mut problems = Vec::new();
    for (role, ids) in &role_ids {
        let state = states
            .iter()
            .find(|state| state.role == *role)
            .expect("one state per role");
        if state.present && state.processed < ids.len() {
            problems.push(ImportProblem {
                code: "state_incomplete",
                role: Some(role),
                count: None,
            });
        }
        if state.unknown > 0 {
            problems.push(ImportProblem {
                code: "state_unknown",
                role: Some(role),
                count: None,
            });
        }
    }
    for (role, count) in &invalid_names {
        problems.push(ImportProblem {
            code: "invalid_name",
            role: Some(role),
            count: Some(*count),
        });
    }

    let unresolved_threads = unresolved
        .iter()
        .map(|entry| entry.thread_id.clone())
        .collect::<HashSet<_>>()
        .len();
    let attachment_counts = attachment_counts(connection, channel_id)?;
    let mut counts = Counts {
        messages: cumulative_entries.len(),
        unresolved_threads,
        ..Counts::default()
    };
    for entry in &cumulative_entries {
        if entry.thread_id == entry.message_id {
            counts.roots += 1;
        } else {
            counts.replies += 1;
        }
        if let Some(message) = scanned.get(&entry.message_id) {
            counts.bytes = counts.bytes.saturating_add(message.bytes);
        }
        if let Some(message) = new_messages
            .iter()
            .find(|message| message.message_id == entry.message_id)
        {
            counts.attachments += message.attachments.len();
        } else {
            counts.attachments += attachment_counts
                .get(&entry.message_id)
                .copied()
                .unwrap_or(0);
        }
    }

    Ok(ImportPlan {
        channel_id: channel_id.to_owned(),
        channel: channel.to_owned(),
        legacy_channel_id,
        share_root,
        role_map: role_map.clone(),
        new_messages,
        skipped,
        honoured_retirements: honoured,
        unresolved,
        states,
        problems,
        has_more,
        ordered_digest,
        counts,
    })
}

/// The read-only preflight: scan the share, then build the plan from the
/// journal. Kept for unit tests; the service runs the scan on a worker and then
/// `build_plan` on its own thread.
#[cfg(test)]
pub fn preflight(
    connection: &Connection,
    share: &Path,
    channel_id: &str,
    channel: &str,
    role_map: &RoleMap,
) -> Result<ImportPlan, ErrorBody> {
    let scan = scan_share(share)?;
    build_plan(connection, scan, channel_id, channel, role_map)
}

/// One existing journal message, with every recorded legacy digest.
struct Existing {
    thread_id: String,
    created_at: String,
    evicted: bool,
    legacy_digests: Vec<String>,
}

fn existing_messages(
    connection: &Connection,
    channel_id: &str,
    role_map: &RoleMap,
) -> Result<HashMap<String, Existing>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT message_id, thread_id, created_at, evicted_at
             FROM messages WHERE channel_id = ?1",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut messages = HashMap::new();
    for row in rows {
        let (message_id, thread_id, created_at, evicted_at) = row.map_err(|_| journal_error())?;
        messages.insert(
            message_id,
            Existing {
                thread_id,
                created_at,
                evicted: evicted_at.is_some(),
                legacy_digests: Vec::new(),
            },
        );
    }
    // Attach the import provenance, then the live-ingest provenance.
    let mut provenance = connection
        .prepare(
            "SELECT legacy_message_id, manifest_digest, legacy_created_at
             FROM legacy_import_messages WHERE channel_id = ?1",
        )
        .map_err(|_| journal_error())?;
    let rows = provenance
        .query_map(params![channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|_| journal_error())?;
    for row in rows {
        let (message_id, digest, legacy_created_at) = row.map_err(|_| journal_error())?;
        if let Some(existing) = messages.get_mut(&message_id) {
            if let Some(digest) = digest {
                existing.legacy_digests.push(digest);
            }
            existing.created_at = legacy_created_at;
        }
    }
    let mut ingest = connection
        .prepare(
            "SELECT legacy_message_id, manifest_digest FROM legacy_ingest WHERE channel_id = ?1",
        )
        .map_err(|_| journal_error())?;
    let rows = ingest
        .query_map(params![channel_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|_| journal_error())?;
    for row in rows {
        let (message_id, digest) = row.map_err(|_| journal_error())?;
        if let Some(existing) = messages.get_mut(&message_id)
            && let Some(digest) = digest
            && !existing.legacy_digests.iter().any(|known| known == &digest)
        {
            existing.legacy_digests.push(digest);
        }
    }
    // A locally published message is already present in the channel with the
    // digest the writer published (S10-R8). Recompute it from the journal so a
    // delta import treats our own message as present instead of a conflict.
    let mut published = connection
        .prepare(
            "SELECT message_id FROM legacy_publish
             WHERE channel_id = ?1 AND state = 'published'",
        )
        .map_err(|_| journal_error())?;
    let rows = published
        .query_map(params![channel_id], |row| row.get::<_, String>(0))
        .map_err(|_| journal_error())?;
    let mut published_ids = Vec::new();
    for row in rows {
        published_ids.push(row.map_err(|_| journal_error())?);
    }
    for message_id in published_ids {
        if !messages.contains_key(&message_id) {
            continue;
        }
        if let Some(digest) =
            adapter::published_manifest_digest(connection, channel_id, &message_id, role_map)?
            && let Some(existing) = messages.get_mut(&message_id)
            && !existing.legacy_digests.iter().any(|known| known == &digest)
        {
            existing.legacy_digests.push(digest);
        }
    }
    Ok(messages)
}

/// Every recorded provenance entry, keyed by message ID.
fn provenance_entries(
    connection: &Connection,
    channel_id: &str,
) -> Result<HashMap<String, CumulativeEntry>, ErrorBody> {
    let mut entries = HashMap::new();
    let mut import = connection
        .prepare(
            "SELECT legacy_message_id, thread_id, legacy_created_at, manifest_digest
             FROM legacy_import_messages WHERE channel_id = ?1",
        )
        .map_err(|_| journal_error())?;
    let rows = import
        .query_map(params![channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|_| journal_error())?;
    for row in rows {
        let (message_id, thread_id, created_at, digest) = row.map_err(|_| journal_error())?;
        if let Some(digest) = digest {
            entries.insert(
                message_id.clone(),
                CumulativeEntry {
                    created_at,
                    message_id,
                    thread_id,
                    manifest_digest: digest,
                },
            );
        }
    }
    let mut ingest = connection
        .prepare(
            "SELECT i.legacy_message_id, m.thread_id, m.created_at, i.manifest_digest
             FROM legacy_ingest i
             JOIN messages m ON m.channel_id = i.channel_id AND m.message_id = i.message_id
             WHERE i.channel_id = ?1",
        )
        .map_err(|_| journal_error())?;
    let rows = ingest
        .query_map(params![channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|_| journal_error())?;
    for row in rows {
        let (message_id, thread_id, created_at, digest) = row.map_err(|_| journal_error())?;
        if let Some(digest) = digest {
            entries
                .entry(message_id.clone())
                .or_insert(CumulativeEntry {
                    created_at,
                    message_id,
                    thread_id,
                    manifest_digest: digest,
                });
        }
    }
    Ok(entries)
}

fn attachment_counts(
    connection: &Connection,
    channel_id: &str,
) -> Result<HashMap<String, usize>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT message_id, count(*) FROM message_attachments
             WHERE channel_id = ?1 GROUP BY message_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|_| journal_error())?;
    let mut counts = HashMap::new();
    for row in rows {
        let (message_id, count) = row.map_err(|_| journal_error())?;
        counts.insert(message_id, count.max(0) as usize);
    }
    Ok(counts)
}

/// Canonicalise the share root for reading only. A missing share is retryable;
/// a symlink, reparse point or `..` path is a usage refusal.
fn canonical_share(share: &Path) -> Result<PathBuf, ErrorBody> {
    // The service runs in a folder of its own, not where the command was typed.
    if !share.is_absolute() {
        return Err(ErrorBody::invalid_request());
    }
    if share
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ErrorBody::invalid_request());
    }
    let metadata = match fs::symlink_metadata(share) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ErrorBody::legacy_share_unavailable());
        }
        Err(_) => return Err(ErrorBody::legacy_share_unavailable()),
    };
    if metadata.file_type().is_symlink() {
        return Err(ErrorBody::invalid_request());
    }
    if !metadata.is_dir() {
        return Err(ErrorBody::invalid_request());
    }
    let canonical = fs::canonicalize(share).map_err(|_| ErrorBody::legacy_share_unavailable())?;
    crate::ipc::refuse_reparse(&canonical, "legacy share")
        .map_err(|_| ErrorBody::invalid_request())?;
    Ok(canonical)
}

fn read_channel(share_root: &Path) -> Result<protocol::Channel, ErrorBody> {
    let path = share_root.join("channel.json");
    if share::is_reparse(&path) {
        return Err(ErrorBody::legacy_channel_invalid());
    }
    let bytes = share::read_file(&path, MAX_CHANNEL_BYTES)
        .map_err(|_| ErrorBody::legacy_channel_invalid())?;
    protocol::parse_channel(&bytes)
}

fn role_dir(share_root: &Path, role: &str) -> Result<PathBuf, ErrorBody> {
    let path = share_root.join(role);
    if share::is_reparse(&path) {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() => Ok(path),
        _ => Err(ErrorBody::legacy_manifest_mismatch()),
    }
}

fn read_state(
    role_dir: &Path,
    role: &'static str,
    role_ids: &HashSet<String>,
) -> Result<StateReport, ErrorBody> {
    let path = role_dir.join("state.json");
    if share::is_reparse(&path) {
        return Ok(StateReport {
            role,
            present: false,
            processed: 0,
            unknown: 0,
            missing: true,
        });
    }
    match share::read_regular(&path, MAX_STATE_BYTES) {
        Ok(bytes) => match protocol::parse_state(&bytes) {
            Ok(state) => {
                let unknown = state
                    .processed
                    .iter()
                    .filter(|id| !role_ids.contains(id.as_str()))
                    .count();
                Ok(StateReport {
                    role,
                    present: true,
                    processed: state.processed.len(),
                    unknown,
                    missing: false,
                })
            }
            Err(_) => Ok(StateReport {
                role,
                present: true,
                processed: 0,
                unknown: 0,
                missing: false,
            }),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(StateReport {
            role,
            present: false,
            processed: 0,
            unknown: 0,
            missing: true,
        }),
        Err(_) => Ok(StateReport {
            role,
            present: false,
            processed: 0,
            unknown: 0,
            missing: true,
        }),
    }
}

/// Verify one message directory and read every file once. Any structural or
/// digest problem is the one documented `legacy_manifest_mismatch` refusal.
fn scan_message(
    role_dir: &Path,
    role: &'static str,
    name: &str,
) -> Result<PlannedMessage, ErrorBody> {
    let dir = role_dir.join(name);
    if share::is_reparse(&dir) {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    match fs::symlink_metadata(&dir) {
        Ok(metadata) if metadata.is_dir() => {}
        _ => return Err(ErrorBody::legacy_manifest_mismatch()),
    }
    let message_path = dir.join("message.json");
    if share::is_reparse(&message_path) {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    let message_bytes = share::read_regular(&message_path, MAX_CHANNEL_BYTES)
        .map_err(|_| ErrorBody::legacy_manifest_mismatch())?;
    let message = protocol::parse_message(&message_bytes)
        .map_err(|_| ErrorBody::legacy_manifest_mismatch())?;
    if message.message_id != name || message.sender_role != role {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    let peer = if role == ROLE_OWNER {
        ROLE_INFRA
    } else {
        ROLE_OWNER
    };
    if message.recipient_role != peer {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    if message.parent_id.is_none() {
        if message.thread_id != message.message_id {
            return Err(ErrorBody::legacy_manifest_mismatch());
        }
    } else if message.thread_id == message.message_id
        || message.parent_id.as_deref() == Some(message.message_id.as_str())
    {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    if message.subject.chars().count() > crate::contract::SUBJECT_BYTES {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    if message.kind == threads::STATUS
        && message.subject.chars().count() > threads::MAX_STATUS_MARKER
    {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    if matches!(message.body_file.as_str(), "message.json" | "manifest.json") {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }

    let manifest_path = dir.join("manifest.json");
    if share::is_reparse(&manifest_path) {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    let manifest_bytes = share::read_regular(&manifest_path, MAX_MANIFEST_BYTES)
        .map_err(|_| ErrorBody::legacy_manifest_mismatch())?;
    if manifest_bytes.len() > MAX_MANIFEST_JSON {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    let manifest: Manifest = protocol::parse_manifest(&manifest_bytes)
        .map_err(|_| ErrorBody::legacy_manifest_mismatch())?;
    if attachments::manifest_digest(&manifest.entries()) != manifest.manifest_digest {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }

    let body_path = share::join(&dir, &message.body_file);
    if share::is_reparse(&body_path) {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    let body_bytes = share::read_regular(&body_path, BODY_BYTES as u64)
        .map_err(|_| ErrorBody::legacy_manifest_mismatch())?;
    let body =
        String::from_utf8(body_bytes.clone()).map_err(|_| ErrorBody::legacy_manifest_mismatch())?;

    // The directory holds exactly the manifest entries except `manifest.json`.
    let entries = manifest.entries();
    let listing = share::list_dir(&dir).map_err(|_| ErrorBody::legacy_manifest_mismatch())?;
    if listing.invalid > 0 {
        // A name that is not portable text cannot be verified against the
        // manifest; refuse the run rather than silently drop the entry.
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    let mut actual: HashSet<String> = HashSet::new();
    for entry in listing.names {
        if entry == "manifest.json" {
            continue;
        }
        let path = dir.join(&entry);
        if share::is_reparse(&path) {
            return Err(ErrorBody::legacy_manifest_mismatch());
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => {
                actual.insert(entry);
            }
            _ => return Err(ErrorBody::legacy_manifest_mismatch()),
        }
    }
    for entry in &entries {
        if entry.name == "manifest.json" || !actual.contains(&entry.name) {
            return Err(ErrorBody::legacy_manifest_mismatch());
        }
    }
    for name in &actual {
        if !entries.iter().any(|entry| &entry.name == name) {
            return Err(ErrorBody::legacy_manifest_mismatch());
        }
    }
    let message_entry = entries
        .iter()
        .find(|entry| entry.name == "message.json")
        .ok_or_else(ErrorBody::legacy_manifest_mismatch)?;
    if message_entry.size_bytes != message_bytes.len() as u64
        || message_entry.sha256 != hex_sha(&message_bytes)
    {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }
    let body_entry = entries
        .iter()
        .find(|entry| entry.name == message.body_file)
        .ok_or_else(ErrorBody::legacy_manifest_mismatch)?;
    if body_entry.size_bytes != body_bytes.len() as u64 || body_entry.sha256 != hex_sha(&body_bytes)
    {
        return Err(ErrorBody::legacy_manifest_mismatch());
    }

    let canonical_dir =
        fs::canonicalize(&dir).map_err(|_| ErrorBody::legacy_manifest_mismatch())?;
    let mut attachments_out = Vec::new();
    let mut subset_entries = Vec::new();
    let mut bytes = message_bytes.len() as u64 + body_bytes.len() as u64;
    for entry in &entries {
        if entry.name == "message.json" || entry.name == message.body_file {
            continue;
        }
        let path = dir.join(&entry.name);
        let metadata =
            fs::symlink_metadata(&path).map_err(|_| ErrorBody::legacy_manifest_mismatch())?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(ErrorBody::legacy_manifest_mismatch());
        }
        if metadata.len() != entry.size_bytes {
            return Err(ErrorBody::legacy_manifest_mismatch());
        }
        let digest =
            share::sha256_file(&path).map_err(|_| ErrorBody::legacy_manifest_mismatch())?;
        if digest != entry.sha256 {
            return Err(ErrorBody::legacy_manifest_mismatch());
        }
        let canonical =
            fs::canonicalize(&path).map_err(|_| ErrorBody::legacy_manifest_mismatch())?;
        if !canonical.starts_with(&canonical_dir) {
            return Err(ErrorBody::legacy_manifest_mismatch());
        }
        bytes = bytes.saturating_add(entry.size_bytes);
        let index = subset_entries.len() as u32 + 1;
        subset_entries.push(ManifestEntry::new(
            String::new(),
            index,
            entry.name.clone(),
            entry.size_bytes,
            entry.sha256.clone(),
        ));
        attachments_out.push(PlannedAttachment {
            index,
            name: entry.name.clone(),
            size_bytes: entry.size_bytes,
            sha256: entry.sha256.clone(),
            source: SourceInfo {
                canonical,
                size: metadata.len(),
                mtime: metadata.modified().ok(),
            },
        });
    }

    if attachments_out.len() > spool::MAX_MESSAGE_FILES {
        return Err(attachments::quota_exceeded());
    }
    let mut total = 0u64;
    for attachment in &attachments_out {
        if attachment.size_bytes > spool::MAX_FILE_BYTES {
            return Err(attachments::attachment_too_large());
        }
        total = total.saturating_add(attachment.size_bytes);
    }
    if total > spool::MAX_MESSAGE_BYTES {
        return Err(attachments::quota_exceeded());
    }

    let attachment_manifest_digest = if subset_entries.is_empty() {
        None
    } else {
        Some(attachments::manifest_digest(&subset_entries))
    };
    Ok(PlannedMessage {
        message_id: message.message_id,
        thread_id: message.thread_id,
        parent_id: message.parent_id,
        sender_role: message.sender_role,
        recipient_role: message.recipient_role,
        kind: message.kind,
        subject: message.subject,
        body,
        requires_response: message.requires_response,
        created_at: message.created_at,
        legacy_manifest_digest: manifest.manifest_digest,
        manifest_json: String::from_utf8(manifest_bytes)
            .map_err(|_| ErrorBody::legacy_manifest_mismatch())?,
        attachment_manifest_digest,
        attachments: attachments_out,
        bytes,
    })
}

fn hex_sha(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let end = (offset + HASH_CHUNK).min(bytes.len());
        hasher.update(&bytes[offset..end]);
        offset = end;
    }
    format!("{:x}", hasher.finalize())
}

fn journal_error() -> ErrorBody {
    ErrorBody::new("journal_error", false, "The journal operation failed.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;
    use serde_json::json;
    use tempfile::TempDir;

    const CHANNEL: &str = "11111111-1111-4111-8111-111111111111";
    const MESSAGE: &str = "22222222-2222-4222-8222-222222222222";

    fn write_channel(root: &Path) {
        fs::write(
            root.join("channel.json"),
            json!({
                "protocol_version": 1,
                "channel_id": CHANNEL,
                "roles": ["OWNER", "INFRA"],
                "poll_interval_ms": 1000,
                "created_at": "2026-01-02T03:04:05.678Z",
            })
            .to_string(),
        )
        .expect("write channel");
    }

    fn write_message(root: &Path, role: &str, id: &str, parent: Option<&str>) {
        let dir = root.join(role).join(id);
        fs::create_dir_all(&dir).expect("message dir");
        let body = b"synthetic-body";
        fs::write(dir.join("body.txt"), body).expect("write body");
        let message = json!({
            "message_id": id,
            "thread_id": parent.unwrap_or(id),
            "parent_id": parent,
            "sender_role": role,
            "recipient_role": if role == "OWNER" { "INFRA" } else { "OWNER" },
            "kind": if parent.is_some() { "answer" } else { "question" },
            "subject": "synthetic",
            "requires_response": parent.is_none(),
            "created_at": "2026-01-02T03:04:05.678Z",
            "body_file": "body.txt",
        })
        .to_string();
        fs::write(dir.join("message.json"), &message).expect("write message");
        let entries = vec![
            attachments::ManifestEntry::new(
                String::new(),
                1,
                "body.txt".to_owned(),
                body.len() as u64,
                hex_sha(body),
            ),
            attachments::ManifestEntry::new(
                String::new(),
                2,
                "message.json".to_owned(),
                message.len() as u64,
                hex_sha(message.as_bytes()),
            ),
        ];
        let digest = attachments::manifest_digest(&entries);
        fs::write(
            dir.join("manifest.json"),
            json!({
                "files": [
                    {"name": "body.txt", "size_bytes": body.len() as u64, "sha256": hex_sha(body)},
                    {"name": "message.json", "size_bytes": message.len() as u64, "sha256": hex_sha(message.as_bytes())}
                ],
                "manifest_digest": digest,
            })
            .to_string(),
        )
        .expect("write manifest");
    }

    fn journal() -> (TempDir, Journal) {
        let temp = TempDir::new().expect("temp");
        let journal = Journal::open(temp.path().join("journal.sqlite")).expect("journal");
        journal
            .connection()
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES (?1, 1, 'migration', 'stopped', 'stopped', 0,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![CHANNEL],
            )
            .expect("channel");
        (temp, journal)
    }

    fn role_map() -> RoleMap {
        RoleMap {
            owner: "owner".into(),
            infra: "infra".into(),
        }
    }

    #[test]
    fn a_message_follows_its_parent_and_its_thread_and_else_its_age() {
        // (time, ID, parent, thread)
        let messages = vec![
            ("1", "late-parent-reply", Some("root-b"), "root-b"),
            ("2", "root-a", None, "root-a"),
            ("3", "lost", Some("gone"), "gone"),
            ("3", "after-lost", Some("lost"), "gone"),
            ("4", "root-b", None, "root-b"),
            ("5", "reply-known", Some("known"), "known"),
            ("5", "deep", Some("late-parent-reply"), "root-b"),
        ];
        let known = HashSet::from(["known".to_owned()]);
        let (ordered, left, available) = parents_first(messages, known, |message| Place {
            created_at: message.0,
            message_id: message.1,
            parent_id: message.2,
            thread_id: message.3,
        });
        let names = |list: &[(&'static str, &'static str, Option<&str>, &str)]| {
            list.iter().map(|entry| entry.1).collect::<Vec<_>>()
        };
        assert_eq!(
            names(&ordered),
            [
                "root-a",
                "root-b",
                "late-parent-reply",
                "deep",
                "reply-known"
            ]
        );
        assert_eq!(names(&left), ["after-lost", "lost"]);
        assert_eq!(available.len(), 6);

        // Many that wait are not looked at again for every one that goes.
        let many: Vec<(String, bool)> = (0..100_000)
            .map(|number| (format!("{number:06}"), number < 50_000))
            .collect();
        let looked = std::cell::Cell::new(0);
        let (ordered, left, _) = parents_first(many, HashSet::new(), |(id, lost)| {
            looked.set(looked.get() + 1);
            Place {
                created_at: id,
                message_id: id,
                parent_id: lost.then_some("gone"),
                thread_id: id,
            }
        });
        assert_eq!((ordered.len(), left.len()), (50_000, 50_000));
        assert_eq!(looked.get(), 200_000);
    }

    #[test]
    fn preflight_refuses_a_broken_manifest_before_any_write() {
        let (temp, journal) = journal();
        let share = temp.path().join("share");
        fs::create_dir_all(share.join("OWNER")).expect("owner");
        fs::create_dir_all(share.join("INFRA")).expect("infra");
        write_channel(&share);
        write_message(&share, "OWNER", MESSAGE, None);
        fs::write(
            share.join("OWNER").join(MESSAGE).join("body.txt"),
            b"changed",
        )
        .expect("tamper");
        let error = preflight(
            journal.connection(),
            &share,
            CHANNEL,
            "migration",
            &role_map(),
        )
        .expect_err("refused");
        assert_eq!(error.code, "legacy_manifest_mismatch");
        assert_eq!(error.exit_code(), 8);
        let count: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM legacy_import_batches", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }

    // APFS refuses to create a name that is not valid UTF-8.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn preflight_reports_a_non_utf8_role_entry_as_a_problem() {
        use std::os::unix::ffi::OsStringExt;
        let (temp, journal) = journal();
        let share = temp.path().join("share");
        fs::create_dir_all(share.join("OWNER")).expect("owner");
        fs::create_dir_all(share.join("INFRA")).expect("infra");
        write_channel(&share);
        write_message(&share, "OWNER", MESSAGE, None);
        let invalid = std::ffi::OsString::from_vec(vec![b'n', 0x80, b'x']);
        fs::create_dir(share.join("INFRA").join(&invalid)).expect("invalid entry");
        let plan = preflight(
            journal.connection(),
            &share,
            CHANNEL,
            "migration",
            &role_map(),
        )
        .expect("plan");
        assert_eq!(plan.new_messages.len(), 1);
        let problem = plan
            .problems
            .iter()
            .find(|problem| problem.code == "invalid_name")
            .expect("invalid_name problem");
        assert_eq!(problem.role, Some("INFRA"));
        assert_eq!(problem.count, Some(1));
    }

    #[test]
    fn preflight_reports_a_reply_with_an_absent_parent_as_unresolved() {
        let (temp, journal) = journal();
        let share = temp.path().join("share");
        fs::create_dir_all(share.join("OWNER")).expect("owner");
        fs::create_dir_all(share.join("INFRA")).expect("infra");
        write_channel(&share);
        let parent = "33333333-3333-4333-8333-333333333333";
        write_message(&share, "INFRA", MESSAGE, Some(parent));
        let plan = preflight(
            journal.connection(),
            &share,
            CHANNEL,
            "migration",
            &role_map(),
        )
        .expect("plan");
        assert!(plan.new_messages.is_empty());
        assert_eq!(plan.unresolved.len(), 1);
        assert_eq!(plan.unresolved[0].reason, "missing_parent");
        assert_eq!(plan.counts.messages, 0);
        assert_eq!(plan.counts.unresolved_threads, 1);
    }

    #[test]
    fn a_committed_chunk_keeps_legacy_provenance_and_no_wake() {
        let (_temp, mut journal) = journal();
        let share = Path::new("/synthetic/share");
        let message = PlannedMessage {
            message_id: MESSAGE.to_owned(),
            thread_id: MESSAGE.to_owned(),
            parent_id: None,
            sender_role: "OWNER".to_owned(),
            recipient_role: "INFRA".to_owned(),
            kind: "question".to_owned(),
            subject: "synthetic".to_owned(),
            body: "synthetic-body".to_owned(),
            requires_response: true,
            created_at: "2026-01-02T03:04:05.678Z".to_owned(),
            legacy_manifest_digest: "a".repeat(64),
            manifest_json: "{\"files\":[]}".to_owned(),
            attachment_manifest_digest: None,
            attachments: Vec::new(),
            bytes: 12,
        };
        let batch = "44444444-4444-4444-8444-444444444444";
        journal
            .connection()
            .execute(
                "INSERT INTO legacy_import_batches
                 (batch_id, channel_id, legacy_channel_id, share_root, role_map_json,
                  state, started_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'running',
                         '2026-01-01T00:00:00Z')",
                params![
                    batch,
                    CHANNEL,
                    "55555555-5555-4555-8555-555555555555",
                    share.display().to_string(),
                    role_map().to_json(),
                ],
            )
            .unwrap();
        let result = commit_chunk(
            journal.connection_mut(),
            batch,
            CHANNEL,
            &role_map(),
            std::slice::from_ref(&message),
            &[Vec::new()],
        )
        .expect("commit");
        assert_eq!(result.inserted, 1);
        let (sender, actor, name): (String, String, String) = journal
            .connection()
            .query_row(
                "SELECT sender_agent_id, actor_account_id, actor_agent_name
                 FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![CHANNEL, MESSAGE],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(name, "OWNER");
        assert_eq!(actor, "legacy");
        let display: String = journal
            .connection()
            .query_row(
                "SELECT display_name FROM memberships WHERE channel_id = ?1 AND agent_id = ?2",
                params![CHANNEL, sender],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(display, "owner");
        let wake: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM wake_records", [], |row| row.get(0))
            .unwrap();
        assert_eq!(wake, 0);
        let outbox: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))
            .unwrap();
        assert_eq!(outbox, 0);
        // A second identical commit inserts nothing.
        let again = commit_chunk(
            journal.connection_mut(),
            batch,
            CHANNEL,
            &role_map(),
            std::slice::from_ref(&message),
            &[Vec::new()],
        )
        .expect("second commit");
        assert_eq!(again.inserted, 0);
        assert_eq!(again.skipped, 1);
    }

    #[test]
    fn a_changed_message_under_the_same_id_is_a_conflict() {
        let (_temp, mut journal) = journal();
        let mut message = PlannedMessage {
            message_id: MESSAGE.to_owned(),
            thread_id: MESSAGE.to_owned(),
            parent_id: None,
            sender_role: "OWNER".to_owned(),
            recipient_role: "INFRA".to_owned(),
            kind: "question".to_owned(),
            subject: "synthetic".to_owned(),
            body: "synthetic-body".to_owned(),
            requires_response: true,
            created_at: "2026-01-02T03:04:05.678Z".to_owned(),
            legacy_manifest_digest: "a".repeat(64),
            manifest_json: "{\"files\":[]}".to_owned(),
            attachment_manifest_digest: None,
            attachments: Vec::new(),
            bytes: 12,
        };
        let batch = "44444444-4444-4444-8444-444444444444";
        journal
            .connection()
            .execute(
                "INSERT INTO legacy_import_batches
                 (batch_id, channel_id, legacy_channel_id, share_root, role_map_json,
                  state, started_at)
                 VALUES (?1, ?2, ?3, '/synthetic/share', ?4, 'running',
                         '2026-01-01T00:00:00Z')",
                params![
                    batch,
                    CHANNEL,
                    "55555555-5555-4555-8555-555555555555",
                    role_map().to_json(),
                ],
            )
            .unwrap();
        commit_chunk(
            journal.connection_mut(),
            batch,
            CHANNEL,
            &role_map(),
            std::slice::from_ref(&message),
            &[Vec::new()],
        )
        .expect("commit");
        message.legacy_manifest_digest = "b".repeat(64);
        let error = commit_chunk(
            journal.connection_mut(),
            batch,
            CHANNEL,
            &role_map(),
            std::slice::from_ref(&message),
            &[Vec::new()],
        )
        .expect_err("conflict");
        assert_eq!(error.code, "legacy_conflict");
        assert_eq!(error.details.expect("details")["reason"], "content_changed");
        let body: String = journal
            .connection()
            .query_row(
                "SELECT body FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![CHANNEL, MESSAGE],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(body, "synthetic-body");
    }

    #[test]
    fn an_evicted_placeholder_is_honoured_and_never_rehydrated() {
        let (_temp, mut journal) = journal();
        let message = PlannedMessage {
            message_id: MESSAGE.to_owned(),
            thread_id: MESSAGE.to_owned(),
            parent_id: None,
            sender_role: "OWNER".to_owned(),
            recipient_role: "INFRA".to_owned(),
            kind: "question".to_owned(),
            subject: "synthetic".to_owned(),
            body: "synthetic-body".to_owned(),
            requires_response: true,
            created_at: "2026-01-02T03:04:05.678Z".to_owned(),
            legacy_manifest_digest: "a".repeat(64),
            manifest_json: "{\"files\":[]}".to_owned(),
            attachment_manifest_digest: None,
            attachments: Vec::new(),
            bytes: 12,
        };
        let batch = "44444444-4444-4444-8444-444444444444";
        journal
            .connection()
            .execute(
                "INSERT INTO legacy_import_batches
                 (batch_id, channel_id, legacy_channel_id, share_root, role_map_json,
                  state, started_at)
                 VALUES (?1, ?2, ?3, '/synthetic/share', ?4, 'running',
                         '2026-01-01T00:00:00Z')",
                params![
                    batch,
                    CHANNEL,
                    "55555555-5555-4555-8555-555555555555",
                    role_map().to_json(),
                ],
            )
            .unwrap();
        commit_chunk(
            journal.connection_mut(),
            batch,
            CHANNEL,
            &role_map(),
            std::slice::from_ref(&message),
            &[Vec::new()],
        )
        .expect("commit");
        journal
            .connection()
            .execute(
                "UPDATE messages SET body = '', subject = '', manifest_digest = NULL,
                     evicted_at = '2026-02-01T00:00:00Z', eviction_reason = 'local_trim'
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![CHANNEL, MESSAGE],
            )
            .unwrap();
        let result = commit_chunk(
            journal.connection_mut(),
            batch,
            CHANNEL,
            &role_map(),
            std::slice::from_ref(&message),
            &[Vec::new()],
        )
        .expect("honoured");
        assert_eq!(result.inserted, 0);
        assert_eq!(result.honoured, 1);
        let (body, evicted): (String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT body, evicted_at FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![CHANNEL, MESSAGE],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(body, "");
        assert!(evicted.is_some());
    }

    #[test]
    fn a_chunk_refuses_to_commit_when_the_channel_is_no_longer_importable() {
        let (_temp, mut journal) = journal();
        let message = PlannedMessage {
            message_id: MESSAGE.to_owned(),
            thread_id: MESSAGE.to_owned(),
            parent_id: None,
            sender_role: "OWNER".to_owned(),
            recipient_role: "INFRA".to_owned(),
            kind: "question".to_owned(),
            subject: "synthetic".to_owned(),
            body: "synthetic-body".to_owned(),
            requires_response: true,
            created_at: "2026-01-02T03:04:05.678Z".to_owned(),
            legacy_manifest_digest: "a".repeat(64),
            manifest_json: "{\"files\":[]}".to_owned(),
            attachment_manifest_digest: None,
            attachments: Vec::new(),
            bytes: 12,
        };
        let batch = "44444444-4444-4444-8444-444444444444";
        journal
            .connection()
            .execute(
                "INSERT INTO legacy_import_batches
                 (batch_id, channel_id, legacy_channel_id, share_root, role_map_json,
                  state, started_at)
                 VALUES (?1, ?2, ?3, '/synthetic/share', ?4, 'running',
                         '2026-01-01T00:00:00Z')",
                params![
                    batch,
                    CHANNEL,
                    "55555555-5555-4555-8555-555555555555",
                    role_map().to_json(),
                ],
            )
            .unwrap();
        let commit = |journal: &mut Journal| {
            commit_chunk(
                journal.connection_mut(),
                batch,
                CHANNEL,
                &role_map(),
                std::slice::from_ref(&message),
                &[Vec::new()],
            )
            .expect("commit")
        };
        let messages = |journal: &Journal| -> i64 {
            journal
                .connection()
                .query_row(
                    "SELECT count(*) FROM messages WHERE channel_id = ?1",
                    params![CHANNEL],
                    |row| row.get(0),
                )
                .unwrap()
        };

        // A channel started between chunks stops the batch without a write.
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'running' WHERE channel_id = ?1",
                params![CHANNEL],
            )
            .unwrap();
        let stopped = commit(&mut journal);
        assert!(stopped.stopped);
        assert_eq!(stopped.inserted, 0);
        assert_eq!(messages(&journal), 0);

        // A local lifecycle job in progress stops the batch.
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'stopped' WHERE channel_id = ?1",
                params![CHANNEL],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO local_trims
                 (trim_id, channel_id, scope, trigger, cutoff, high_water_seq,
                  generation, state, counts_json, error_class, created_at,
                  updated_at, completed_at)
                 VALUES ('66666666-6666-4666-8666-666666666666', ?1, 'local',
                         'manual', '2026-02-01T00:00:00Z', 0, 1, 'pending',
                         '{}', NULL, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', NULL)",
                params![CHANNEL],
            )
            .unwrap();
        let stopped = commit(&mut journal);
        assert!(stopped.stopped);
        assert_eq!(messages(&journal), 0);
        // One that was cut off does not keep the channel closed for ever.
        let ended = crate::retention::abandon_interrupted_trims(journal.connection()).unwrap();
        assert_eq!(ended, 1);
        assert!(channel_is_importable(journal.connection(), CHANNEL).unwrap());

        // A running legacy adapter (the channel was started) stops the batch.
        journal
            .connection()
            .execute(
                "INSERT INTO legacy_attachments
                 (channel_id, share_root, role, role_map_json, legacy_channel_id,
                  protocol_version, poll_interval_ms, state, freeze_reason,
                  attached_at, updated_at)
                 VALUES (?1, '/synthetic/share', 'OWNER', ?2,
                         '55555555-5555-4555-8555-555555555555', 1, 1000,
                         'running', NULL, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![CHANNEL, role_map().to_json()],
            )
            .unwrap();
        let stopped = commit(&mut journal);
        assert!(stopped.stopped);
        assert_eq!(messages(&journal), 0);

        // An attached but stopped channel is the frozen cutover target and is
        // importable.
        journal
            .connection()
            .execute(
                "UPDATE legacy_attachments SET state = 'idle' WHERE channel_id = ?1",
                params![CHANNEL],
            )
            .unwrap();
        let committed = commit(&mut journal);
        assert!(!committed.stopped);
        assert_eq!(committed.inserted, 1);
        assert_eq!(messages(&journal), 1);
    }

    #[test]
    fn a_synthetic_manifest_is_never_created_by_preflight() {
        let (temp, journal) = journal();
        let share = temp.path().join("share");
        fs::create_dir_all(share.join("OWNER")).expect("owner");
        fs::create_dir_all(share.join("INFRA")).expect("infra");
        write_channel(&share);
        write_message(&share, "OWNER", MESSAGE, None);
        let before = fs::read_dir(&share).expect("read").count();
        preflight(
            journal.connection(),
            &share,
            CHANNEL,
            "migration",
            &role_map(),
        )
        .expect("plan");
        let after = fs::read_dir(&share).expect("read").count();
        assert_eq!(before, after);
        assert!(!share.join("OWNER/.lock").exists());
    }

    #[test]
    fn preflight_never_creates_a_membership() {
        let (temp, journal) = journal();
        let share = temp.path().join("share");
        fs::create_dir_all(share.join("OWNER")).expect("owner");
        fs::create_dir_all(share.join("INFRA")).expect("infra");
        write_channel(&share);
        write_message(&share, "OWNER", MESSAGE, None);
        preflight(
            journal.connection(),
            &share,
            CHANNEL,
            "migration",
            &role_map(),
        )
        .expect("plan");
        let count: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM memberships WHERE channel_id = ?1",
                params![CHANNEL],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
}
