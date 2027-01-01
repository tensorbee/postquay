//! Local channels, memberships and workspace bindings.
//!
//! Channel switches and bindings persist in journal schema 1. Binding requests
//! must carry an absolute directory. Agent work is scoped by an approved
//! session that pins one binding, channel generation, agent and canonical
//! root; there is no ambient directory fallback.

use crate::domain::ErrorBody;
use crate::file_io::FilePool;
use crate::profiles::{self, ProfileRuntime};
use crate::spool::Spool;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub fn create_channel(
    connection: &mut Connection,
    channel: &str,
    agent: &str,
) -> Result<Value, ErrorBody> {
    if !valid_name(channel) || !valid_name(agent) {
        return Err(invalid_name());
    }
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    let exists: bool = transaction
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM channels
                 WHERE name = ?1 AND profile_id IS NULL
             )",
            params![channel],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if exists {
        let agent_id: Option<(String, String)> = transaction
            .query_row(
                "SELECT m.channel_id, m.agent_id FROM memberships m
                 JOIN channels c ON c.channel_id = m.channel_id
                 WHERE c.name = ?1 AND c.profile_id IS NULL AND m.display_name = ?2",
                params![channel, agent],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| journal_error())?;
        let folders = match agent_id {
            Some((channel_id, agent_id)) => agent_folders(&transaction, &channel_id, &agent_id)?,
            None => Vec::new(),
        };
        return Err(channel_exists().with_details(json!({ "agent_folders": folders })));
    }

    let channel_id = Uuid::new_v4().to_string();
    let agent_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO channels
             (channel_id, generation, name, desired_state, observed_state,
              policy_revision, created_at, updated_at)
             VALUES (?1, 1, ?2, 'stopped', 'stopped', 0,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![&channel_id, channel],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "INSERT INTO agents (agent_id, display_name, created_at)
             VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![&agent_id, agent],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
             VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![&channel_id, &agent_id, agent],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;

    Ok(json!({
        "channel_id": channel_id,
        "channel": channel,
        "generation": 1,
        "agent_id": agent_id,
        "agent": agent,
        "desired": "stopped",
        "profile": Value::Null,
        "profile_id": Value::Null,
        "remote_channel_id": Value::Null,
    }))
}

/// The folders an agent works in, the newest first. Some may be gone by now.
fn agent_folders(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<Vec<String>, ErrorBody> {
    connection
        .prepare(
            "SELECT canonical_root FROM bindings
             WHERE channel_id = ?1 AND agent_id = ?2 AND enabled = 1
             ORDER BY created_at DESC, binding_id LIMIT 50",
        )
        .and_then(|mut statement| {
            statement
                .query_map(params![channel_id, agent_id], |row| row.get(0))?
                .collect()
        })
        .map_err(|_| journal_error())
}

/// A resolved local channel row. `profile_id` is `None` for a local channel.
#[derive(Clone)]
pub struct ChannelRef {
    pub channel_id: String,
    pub name: String,
    pub generation: i64,
    pub desired: String,
    pub profile_id: Option<String>,
    pub profile: Option<String>,
    pub remote_channel_id: Option<String>,
    /// F-039: the durable local detach marker; `None` while attached.
    pub detached_at: Option<String>,
    /// F-039: the last explicit local cache removal.
    pub cache_cleared_at: Option<String>,
}

/// Resolve exactly one channel by name and optional profile. Without a profile
/// a name present under two profiles fails `ambiguous_channel`; it is never
/// silently picked.
pub fn resolve_channel(
    connection: &Connection,
    name: &str,
    profile: Option<&str>,
) -> Result<ChannelRef, ErrorBody> {
    // A lookup may name a local purged-channel tombstone (for status, export and
    // inspection); creation still requires a valid short name.
    if !crate::names::is_valid_lookup_name(name) {
        return Err(invalid_name());
    }
    let rows = match profile {
        Some(profile) => {
            if !crate::client::validate_profile_name(profile) {
                return Err(invalid_profile());
            }
            let mut statement = connection
                .prepare(
                    "SELECT c.channel_id, c.name, c.generation, c.desired_state,
                            c.observed_state, c.profile_id, p.name, c.remote_channel_id,
                            c.detached_at, c.cache_cleared_at
                     FROM channels c
                     JOIN profiles p ON p.profile_id = c.profile_id
                     WHERE c.name = ?1 AND p.name = ?2
                     ORDER BY c.channel_id",
                )
                .map_err(|_| journal_error())?;
            statement
                .query_map(params![name, profile], channel_ref_row)
                .map_err(|_| journal_error())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| journal_error())?
        }
        None => {
            let mut statement = connection
                .prepare(
                    "SELECT c.channel_id, c.name, c.generation, c.desired_state,
                            c.observed_state, c.profile_id, p.name, c.remote_channel_id,
                            c.detached_at, c.cache_cleared_at
                     FROM channels c
                     LEFT JOIN profiles p ON p.profile_id = c.profile_id
                     WHERE c.name = ?1
                     ORDER BY (c.profile_id IS NOT NULL), COALESCE(p.name, ''), c.channel_id",
                )
                .map_err(|_| journal_error())?;
            statement
                .query_map(params![name], channel_ref_row)
                .map_err(|_| journal_error())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| journal_error())?
        }
    };
    only_channel(rows)
}

/// The channel with this name that exists only on this computer, even when a
/// server has one with the same name.
pub fn resolve_local_channel(connection: &Connection, name: &str) -> Result<ChannelRef, ErrorBody> {
    if !crate::names::is_valid_lookup_name(name) {
        return Err(invalid_name());
    }
    let mut statement = connection
        .prepare(
            "SELECT channel_id, name, generation, desired_state, observed_state, profile_id,
                    NULL, remote_channel_id, detached_at, cache_cleared_at
             FROM channels WHERE name = ?1 AND profile_id IS NULL ORDER BY channel_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![name], channel_ref_row)
        .map_err(|_| journal_error())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())?;
    only_channel(rows)
}

/// The channel of a legacy command. A legacy share only ever belongs to a local
/// channel, so a shared one of the same name does not matter. It is found only
/// when there is no local one, and the command then says that it cannot be used.
pub fn resolve_legacy_channel(
    connection: &Connection,
    name: &str,
) -> Result<ChannelRef, ErrorBody> {
    match resolve_local_channel(connection, name) {
        Err(error) if error.code == "unknown_channel" => resolve_channel(connection, name, None),
        resolved => resolved,
    }
}

/// Stop the channel of a legacy share.
pub fn stop_legacy_channel(connection: &Connection, name: &str) -> Result<Value, ErrorBody> {
    let resolved = resolve_legacy_channel(connection, name)?;
    set_resolved_state(connection, resolved, "stopped")
}

fn only_channel(rows: Vec<ChannelRef>) -> Result<ChannelRef, ErrorBody> {
    match rows.len() {
        0 => Err(unknown_channel()),
        1 => Ok(rows.into_iter().next().expect("one channel")),
        _ => Err(ErrorBody::ambiguous_channel()),
    }
}

fn channel_ref_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChannelRef> {
    Ok(ChannelRef {
        channel_id: row.get(0)?,
        name: row.get(1)?,
        generation: row.get(2)?,
        desired: row.get(3)?,
        profile_id: row.get(5)?,
        profile: row.get(6)?,
        remote_channel_id: row.get(7)?,
        detached_at: row.get(8)?,
        cache_cleared_at: row.get(9)?,
    })
}

#[cfg(test)]
pub fn set_channel_state(
    connection: &Connection,
    channel: &str,
    profile: Option<&str>,
    desired: &str,
) -> Result<Value, ErrorBody> {
    let resolved = resolve_channel(connection, channel, profile)?;
    set_resolved_state(connection, resolved, desired)
}

/// The same for a channel that is already chosen.
pub fn set_resolved_state(
    connection: &Connection,
    resolved: ChannelRef,
    desired: &str,
) -> Result<Value, ErrorBody> {
    if desired == "running" && channel_purged(connection, &resolved.channel_id)? {
        // A confirmed purge is irreversible on this device: the channel can
        // never be restarted or reattached (S7-R7), even if also detached.
        return Err(ErrorBody::channel_purged());
    }
    if desired == "running" && resolved.detached_at.is_some() {
        return Err(ErrorBody::channel_detached());
    }
    // What the server said about the channel stays visible. A start is still
    // allowed on an archived channel, because a stopped one does not sync: it is
    // how this computer learns that somebody restored it.
    // Wrap both writes in a savepoint so a transient SQLite failure clearing
    // `sync_cursors.drain_pending` never leaves `channels.desired_state`
    // committed as `stopped` while the caller receives `journal_error`
    // (LC48B-001).
    connection
        .execute_batch("SAVEPOINT set_resolved_state")
        .map_err(|_| journal_error())?;
    let step = (|| -> rusqlite::Result<String> {
        let observed: String = connection.query_row(
            "UPDATE channels
             SET desired_state = ?1,
                 observed_state = CASE
                     WHEN observed_state = 'purged' AND ?1 = 'stopped' THEN 'purged'
                     WHEN detached_at IS NOT NULL AND ?1 = 'stopped' THEN 'detached'
                     WHEN observed_state IN ('archived', 'provisioning') THEN observed_state
                     WHEN observed_state = 'membership_revoked'
                          AND ?1 = 'stopped' THEN observed_state
                     ELSE ?1 END,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?2
             RETURNING observed_state",
            params![desired, &resolved.channel_id],
            |row| row.get(0),
        )?;
        if desired == "stopped" {
            connection.execute(
                "UPDATE sync_cursors SET drain_pending = 0 WHERE channel_id = ?1",
                params![&resolved.channel_id],
            )?;
        }
        connection.execute_batch("RELEASE SAVEPOINT set_resolved_state")?;
        Ok(observed)
    })();
    let observed = match step {
        Ok(observed) => observed,
        Err(_) => {
            let _ = connection.execute_batch(
                "ROLLBACK TO SAVEPOINT set_resolved_state; RELEASE SAVEPOINT set_resolved_state;",
            );
            return Err(journal_error());
        }
    };
    Ok(json!({
        "channel_id": resolved.channel_id,
        "channel": resolved.name,
        "generation": resolved.generation,
        "desired": desired,
        "observed": observed,
        "profile": resolved.profile,
        "profile_id": resolved.profile_id,
        "remote_channel_id": resolved.remote_channel_id,
        "detached_at": resolved.detached_at,
        "cache_cleared_at": resolved.cache_cleared_at,
    }))
}

/// Resolve a channel for detach/reattach. A local channel has no profile, so a
/// profile-scoped lookup does not find it; recognise it by name and fail closed
/// with `unsupported` instead of `unknown_channel` (F-039).
pub fn resolve_lifecycle_channel(
    connection: &Connection,
    channel: &str,
    profile: &str,
) -> Result<ChannelRef, ErrorBody> {
    match resolve_channel(connection, channel, Some(profile)) {
        Ok(resolved) => Ok(resolved),
        Err(error) if error.code == "unknown_channel" => {
            if let Ok(local) = resolve_channel(connection, channel, None)
                && local.profile_id.is_none()
            {
                return Err(ErrorBody::unsupported_detach());
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

/// One local detach request (F-039). No server call is ever made.
#[derive(Debug, Clone, Default)]
pub struct DetachOptions {
    pub keep_held: bool,
    pub discard_pending: bool,
    pub export: Option<PathBuf>,
    pub remove_cache: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct PendingCounts {
    queued: i64,
    uncertain: i64,
    held: i64,
    quarantined: i64,
}

impl PendingCounts {
    fn total(self) -> i64 {
        self.queued + self.uncertain + self.held + self.quarantined
    }

    fn json(self) -> Value {
        json!({
            "queued": self.queued,
            "uncertain": self.uncertain,
            "held": self.held,
            "quarantined": self.quarantined,
        })
    }
}

const PENDING_COUNTS_SQL: &str = "SELECT
               (SELECT COUNT(*) FROM outbox
                 WHERE +channel_id = ?1 AND state = 'queued'),
               (SELECT COUNT(*) FROM outbox
                 WHERE +channel_id = ?1 AND state = 'uncertain'),
               (SELECT COUNT(*) FROM held_drafts WHERE channel_id = ?1)";

fn pending_counts(connection: &Connection, channel_id: &str) -> Result<PendingCounts, ErrorBody> {
    let mut counts = connection
        .query_row(PENDING_COUNTS_SQL, params![channel_id], |row| {
            Ok(PendingCounts {
                queued: row.get(0)?,
                uncertain: row.get(1)?,
                held: row.get(2)?,
                quarantined: 0,
            })
        })
        .map_err(|_| journal_error())?;
    counts.quarantined = crate::sync_quarantine::count(connection, channel_id)?;
    Ok(counts)
}

/// Detach one remote channel locally. One short `BEGIN IMMEDIATE` transaction
/// settles pending work, deletes every binding and marks the channel detached;
/// no worker request and no network call are made. Cache row deletion shares
/// the transaction. Explicit cache removal checks file deletion afterwards.
#[allow(clippy::too_many_arguments)]
pub fn detach(
    connection: &mut Connection,
    state_dir: &Path,
    files: &FilePool,
    spool: &Spool,
    channel: &str,
    profile: &str,
    options: &DetachOptions,
) -> Result<Value, ErrorBody> {
    // `--keep-held` and `--discard-pending` are exclusive choices. Refuse the
    // combination before resolving the channel or touching the journal so a
    // contradictory request can never discard work it was told to keep
    // (docs/removal.md step 1).
    if options.keep_held && options.discard_pending {
        return Err(ErrorBody::invalid_request());
    }
    let resolved = resolve_lifecycle_channel(connection, channel, profile)?;
    if resolved.profile_id.is_none() || resolved.remote_channel_id.is_none() {
        return Err(ErrorBody::unsupported_detach());
    }
    // Its history can still be removed afterwards. A channel that was deleted on
    // the server, or whose membership ended, cannot be attached again for that.
    if resolved.detached_at.is_some() && !options.remove_cache {
        return Err(ErrorBody::channel_detached());
    }
    let pending = pending_counts(connection, &resolved.channel_id)?;
    if pending.total() > 0
        && !options.keep_held
        && !options.discard_pending
        && options.export.is_none()
    {
        return Err(ErrorBody::pending_work(pending.json()));
    }
    // A purged channel's history may be removed only after its quarantine is
    // settled; otherwise the operator still has unsent material to inspect.
    if options.remove_cache && !options.discard_pending && pending.quarantined > 0 {
        return Err(ErrorBody::pending_work(pending.json()));
    }
    // Export copies are written before the transaction and never settle the
    // rows by themselves; export alone still refuses below.
    let exported = match &options.export {
        Some(directory) => export_pending(connection, &resolved.channel_id, directory)?,
        None => 0,
    };

    let mut spool_ids = Vec::new();
    let mut cache_files = Vec::new();
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    let detached: Option<Option<String>> = transaction
        .query_row(
            "SELECT detached_at FROM channels WHERE channel_id = ?1",
            params![&resolved.channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    if detached.flatten().is_some() && !options.remove_cache {
        return Err(ErrorBody::channel_detached());
    }
    let pending = pending_counts(&transaction, &resolved.channel_id)?;
    if pending.total() > 0 && !options.keep_held && !options.discard_pending {
        return Err(ErrorBody::pending_work(pending.json()));
    }
    if options.keep_held {
        crate::messages::hold_channel_in_transaction(
            &transaction,
            &resolved.channel_id,
            "channel_detached",
        )?;
    }
    // Those that are discarded although they may have been delivered.
    let mut may_have_arrived = 0;
    if options.discard_pending {
        may_have_arrived =
            crate::messages::count_may_have_arrived(&transaction, &resolved.channel_id)?;
        spool_ids =
            discard_pending_rows(&transaction, &resolved.channel_id, !options.remove_cache)?;
    }
    if options.remove_cache {
        let after = pending_counts(&transaction, &resolved.channel_id)?;
        if after.total() > 0 {
            return Err(ErrorBody::pending_work(after.json()));
        }
        let rows =
            crate::attachments::clear_channel_cache_rows(&transaction, &resolved.channel_id)?;
        cache_files = rows.cache_files;
        spool_ids = rows.spool_ids;
    }
    transaction
        .execute(
            "DELETE FROM bindings WHERE channel_id = ?1",
            params![&resolved.channel_id],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE channels
             SET desired_state = 'stopped',
                 observed_state = CASE WHEN observed_state = 'purged'
                     THEN 'purged' ELSE 'detached' END,
                 detached_at = COALESCE(detached_at, strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
                 cache_cleared_at = CASE WHEN ?1 = 1 THEN NULL ELSE cache_cleared_at END,
                 -- A revoked server membership and a purge are durable and
                 -- cannot be rediscovered offline, so keep them across a detach.
                 -- The same goes for an archive: its event is behind the cursor
                 -- and is not sent again (LC58B-001). One from before the server
                 -- went back to a backup proves nothing.
                 last_error = CASE
                     WHEN last_error IN
                          ('membership_revoked', 'channel_purged', 'channel_not_open')
                          THEN last_error
                     WHEN observed_state = 'archived'
                          AND COALESCE(last_error, '') <> 'server_regression'
                          THEN 'channel_not_open'
                 END,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?2",
            params![options.remove_cache, &resolved.channel_id],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE sync_cursors SET drain_pending = 0 WHERE channel_id = ?1",
            params![&resolved.channel_id],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;

    // Files are removed only after the rows commit, so a failed transaction
    // never leaves a row pointing at a deleted file (S5-R3).
    let mut removed = HashSet::new();
    let cache_cleared = if options.remove_cache {
        let (found, mut complete) =
            crate::attachments::channel_cache_files(state_dir, &resolved.channel_id);
        complete &= crate::spool::remove_orphaned(connection, spool, &spool_ids)?;
        cache_files.extend(found);
        // Unlink synchronously so reattachment cannot hydrate the same paths
        // before this removal finishes.
        for path in cache_files {
            if removed.insert(path.clone())
                && let Err(error) = std::fs::remove_file(&path)
            {
                complete &= error.kind() == std::io::ErrorKind::NotFound;
            }
        }
        if complete {
            connection
                .execute(
                    "UPDATE channels SET cache_cleared_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                     WHERE channel_id = ?1",
                    params![&resolved.channel_id],
                )
                .map_err(|_| journal_error())?;
        }
        complete
    } else {
        for id in spool_ids {
            files.remove(&spool.file_path(&id));
            files.remove(&spool.temp_path(&id));
        }
        false
    };

    let (detached_at, cache_cleared_at): (Option<String>, Option<String>) = connection
        .query_row(
            "SELECT detached_at, cache_cleared_at FROM channels WHERE channel_id = ?1",
            params![&resolved.channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| journal_error())?;
    Ok(json!({
        "channel_id": resolved.channel_id,
        "channel": resolved.name,
        "profile": resolved.profile,
        "profile_id": resolved.profile_id,
        "remote_channel_id": resolved.remote_channel_id,
        "generation": resolved.generation,
        "detached": true,
        "detached_at": detached_at,
        "cache_cleared": cache_cleared,
        "cache_cleanup_incomplete": options.remove_cache && !cache_cleared,
        "cache_cleared_at": cache_cleared_at,
        "queued": pending.queued,
        "uncertain": pending.uncertain,
        "held": pending.held,
        "may_have_arrived": may_have_arrived,
        "exported": exported,
    }))
}

/// Delete every pending outbox row, held draft and quarantined send for one
/// channel in the caller's transaction, along with their upload progress.
/// Returns the spool IDs whose files must be removed after the commit. A cache
/// removal keeps the spool rows until it has checked deletion.
fn discard_pending_rows(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
    remove_spool: bool,
) -> Result<Vec<String>, ErrorBody> {
    let spool_ids: Vec<String> = {
        let mut statement = transaction
            .prepare("SELECT spool_id FROM spool_files WHERE channel_id = ?1 ORDER BY spool_id")
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel_id], |row| row.get::<_, String>(0))
            .map_err(|_| journal_error())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| journal_error())?
    };
    for statement in [
        "DELETE FROM outbox WHERE +channel_id = ?1 AND state IN ('queued','uncertain')",
        "DELETE FROM held_drafts WHERE channel_id = ?1",
        "DELETE FROM sync_quarantine WHERE channel_id = ?1",
        "DELETE FROM upload_progress WHERE channel_id = ?1",
    ] {
        transaction
            .execute(statement, params![channel_id])
            .map_err(|_| journal_error())?;
    }
    if remove_spool {
        crate::spool::delete_rows(transaction, &spool_ids).map_err(|_| journal_error())?;
    }
    Ok(spool_ids)
}

/// Write one 0600 JSON file per pending row to an explicit owner-only
/// destination. The payload keeps only the send fields, the operation and the
/// staged manifest; no credential, token or invitation secret is ever present.
fn export_pending(
    connection: &Connection,
    channel_id: &str,
    directory: &Path,
) -> Result<usize, ErrorBody> {
    // A new folder is itself an entry of the one above it.
    let above: Vec<&Path> = directory
        .ancestors()
        .take_while(|folder| !folder.exists())
        .filter_map(Path::parent)
        .collect();
    // Others may use a folder that is there already. The files are private anyway.
    let mut folder = std::fs::DirBuilder::new();
    folder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        folder.mode(0o700);
    }
    folder
        .create(directory)
        .map_err(|_| ErrorBody::export_failed())?;
    let mut rows: Vec<(String, String, Option<String>, String)> = Vec::new();
    {
        let mut statement = connection
            .prepare(
                "SELECT operation_id, message_id, staged_files, payload FROM outbox
                 WHERE +channel_id = ?1 AND state IN ('queued','uncertain')
                 ORDER BY rowid",
            )
            .map_err(|_| journal_error())?;
        let iter = statement
            .query_map(params![channel_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                ))
            })
            .map_err(|_| journal_error())?;
        rows.extend(
            iter.map(|row| row.map_err(|_| journal_error()))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    {
        let mut statement = connection
            .prepare(
                "SELECT operation_id, message_id, payload FROM held_drafts
                 WHERE channel_id = ?1
                 ORDER BY rowid",
            )
            .map_err(|_| journal_error())?;
        let iter = statement
            .query_map(params![channel_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    None,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|_| journal_error())?;
        rows.extend(
            iter.map(|row| row.map_err(|_| journal_error()))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    {
        let mut statement = connection
            .prepare(
                "SELECT operation_id, message_id, staged_files, payload FROM sync_quarantine
                 WHERE channel_id = ?1
                 ORDER BY rowid",
            )
            .map_err(|_| journal_error())?;
        let iter = statement
            .query_map(params![channel_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                ))
            })
            .map_err(|_| journal_error())?;
        rows.extend(
            iter.map(|row| row.map_err(|_| journal_error()))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    for (operation_id, message_id, staged_files, payload) in &rows {
        let mut object = serde_json::from_str::<Value>(payload)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        object.insert("operation_id".into(), json!(operation_id));
        object.insert("message_id".into(), json!(message_id));
        object.insert(
            "may_have_arrived".into(),
            json!(crate::messages::may_have_arrived(connection, operation_id)?),
        );
        let manifest = staged_files
            .clone()
            .or_else(|| object.get("staged_files").map(Value::to_string))
            .unwrap_or_else(|| "[]".to_owned());
        object.insert(
            "staged_files".into(),
            serde_json::from_str::<Value>(&manifest).unwrap_or_else(|_| json!([])),
        );
        let path = directory.join(format!("{operation_id}.json"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Refuse symlinks and never block the single-threaded daemon on a
            // pre-existing FIFO; verify regular-file type, ownership and mode
            // before truncating or writing plaintext message data (LC46B-001).
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(not(unix))]
        {
            options.truncate(true);
        }
        let mut file = options
            .open(&path)
            .map_err(|_| ErrorBody::export_failed())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let metadata = file.metadata().map_err(|_| ErrorBody::export_failed())?;
            let uid = unsafe { libc::geteuid() };
            if !metadata.file_type().is_file() || metadata.uid() != uid {
                return Err(ErrorBody::export_failed());
            }
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|_| ErrorBody::export_failed())?;
            file.set_len(0).map_err(|_| ErrorBody::export_failed())?;
        }
        let text = Value::Object(object).to_string();
        // The originals may be deleted next.
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|_| ErrorBody::export_failed())?;
    }
    for folder in std::iter::once(directory).chain(above) {
        crate::backup::sync_dir(folder).map_err(|_| ErrorBody::export_failed())?;
    }
    Ok(rows.len())
}

/// Reattach a detached remote channel to its existing `remote_self` membership.
/// It only restores the local binding and clears the marker; the channel stays
/// stopped until the operator runs `channel start`.
pub fn reattach(
    connection: &mut Connection,
    channel: &str,
    profile: &str,
    root: Option<&str>,
    agent: Option<&str>,
) -> Result<Value, ErrorBody> {
    let resolved = resolve_lifecycle_channel(connection, channel, profile)?;
    if resolved.profile_id.is_none() || resolved.remote_channel_id.is_none() {
        return Err(ErrorBody::unsupported_detach());
    }
    if channel_purged(connection, &resolved.channel_id)? {
        return Err(ErrorBody::channel_purged());
    }
    if resolved.detached_at.is_none() {
        return Err(ErrorBody::channel_not_detached());
    }
    // A revoked server membership cannot be restored by a local reattach. The
    // marker is kept across detach because it cannot be rediscovered offline.
    let revoked: i64 = connection
        .query_row(
            "SELECT observed_state = 'membership_revoked'
                    OR COALESCE(last_error, '') = 'membership_revoked'
             FROM channels WHERE channel_id = ?1",
            params![&resolved.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if revoked != 0 {
        return Err(ErrorBody::membership_revoked());
    }
    let root = root.ok_or_else(invalid_path)?;
    let canonical = canonical_dir(root)?;
    let root = canonical.to_str().ok_or_else(invalid_path)?.to_owned();
    let remote_agent_name: Option<String> = connection
        .query_row(
            "SELECT remote_agent_name FROM channels WHERE channel_id = ?1",
            params![&resolved.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    // The name the channel was set up with, while it is still this person's. The
    // agent may have been renamed since, or another one may be theirs now.
    let remote_agent_name = match remote_agent_name {
        Some(name) if is_own_agent(connection, &resolved.channel_id, &name)? => Some(name),
        _ => None,
    };
    let agent_name = match agent.map(str::to_owned).or(remote_agent_name) {
        Some(name) => name,
        None => only_own_agent(connection, &resolved.channel_id)?,
    };
    if !valid_name(&agent_name) {
        return Err(invalid_name());
    }
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    let agent_id: Option<String> = transaction
        .query_row(
            "SELECT agent_id FROM memberships
             WHERE channel_id = ?1 AND display_name = ?2 AND origin = 'remote_self'",
            params![&resolved.channel_id, &agent_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let agent_id = agent_id.ok_or_else(membership_revoked)?;
    let existing: Option<String> = transaction
        .query_row(
            "SELECT binding_id FROM bindings
             WHERE channel_id = ?1 AND agent_id = ?2 AND canonical_root = ?3",
            params![&resolved.channel_id, &agent_id, &root],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let binding_id = match existing {
        Some(binding_id) => {
            transaction
                .execute(
                    "UPDATE bindings SET enabled = 1 WHERE binding_id = ?1",
                    params![&binding_id],
                )
                .map_err(|_| journal_error())?;
            binding_id
        }
        None => {
            let binding_id = Uuid::new_v4().to_string();
            transaction
                .execute(
                    "INSERT INTO bindings
                     (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
                     VALUES (?1, ?2, ?3, ?4, 1, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                    params![&binding_id, &resolved.channel_id, &agent_id, &root],
                )
                .map_err(|_| journal_error())?;
            binding_id
        }
    };
    transaction
        .execute(
            "UPDATE channels
             SET detached_at = NULL, desired_state = 'stopped',
                 observed_state = CASE WHEN last_error = 'channel_not_open'
                     THEN 'archived' ELSE 'stopped' END,
                 last_error = NULL,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1",
            params![&resolved.channel_id],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE sync_cursors SET drain_pending = 0 WHERE channel_id = ?1",
            params![&resolved.channel_id],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;
    Ok(json!({
        "reattached": true,
        "binding_id": binding_id,
        "channel_id": resolved.channel_id,
        "channel": resolved.name,
        "profile": resolved.profile,
        "profile_id": resolved.profile_id,
        "remote_channel_id": resolved.remote_channel_id,
        "generation": resolved.generation,
        "agent_id": agent_id,
        "agent": agent_name,
        "root": root,
        "detached_at": Value::Null,
    }))
}

/// Whether a channel was confirmed purged on this device (F-042). The marker is
/// durable: a purge can never be undone locally.
pub(crate) fn channel_purged(connection: &Connection, channel_id: &str) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT observed_state = 'purged'
                    OR COALESCE(last_error, '') = 'channel_purged'
             FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
        .map_err(|_| journal_error())
}

/// Apply a confirmed purge to one local channel (S7-R7). One transaction stops
/// the channel, deletes every binding, marks it `purged`, suppresses its
/// notifications by leaving it stopped, and moves every queued, uncertain and
/// held row into `sync_quarantine` with `channel_purged`. Local history, spool
/// files and `upload_progress` stay readable until the operator removes them.
pub fn apply_purged(
    connection: &mut Connection,
    channel_id: &str,
    generation: i64,
) -> Result<Value, ErrorBody> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    let row: Option<(String, Option<String>)> = transaction
        .query_row(
            "SELECT name, profile_id FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let Some((name, profile_id)) = row else {
        return Err(unknown_channel());
    };
    let report = crate::sync_quarantine::quarantine_purged(&transaction, channel_id)?;
    transaction
        .execute(
            "DELETE FROM bindings WHERE channel_id = ?1",
            params![channel_id],
        )
        .map_err(|_| journal_error())?;
    // Free the display name for a new remote channel with a fresh ID. The
    // tombstone name carries a `~`, so it can never be created as a channel and
    // the scoped name index stays unique; the local history remains readable
    // under it (S7-R7).
    let purged_name = if crate::names::is_purged_local_name(&name) {
        name
    } else {
        purged_name(&transaction, &name, channel_id, profile_id.as_deref())?
    };
    transaction
        .execute(
            "UPDATE channels
             SET name = ?3,
                 desired_state = 'stopped', observed_state = 'purged',
                 last_error = 'channel_purged',
                 generation = MAX(generation, ?2),
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1",
            params![channel_id, generation, purged_name],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE sync_cursors
             SET state = 'idle', snapshot_head = NULL, snapshot_generation = NULL,
                 drain_pending = 0, last_error = 'channel_purged',
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1",
            params![channel_id],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;
    Ok(json!({
        "channel_id": channel_id,
        "observed_state": "purged",
        "quarantined": report.total(),
        "queued": report.queued,
        "uncertain": report.uncertain,
        "held": report.held,
    }))
}

/// Record an observed archive or restore on one bound channel (F-040).
///
/// The server is the authority: `observed_state` becomes `archived` after an
/// archive and `stopped` after a restore. Both keep the binding, stop the
/// channel, and—when `generation > 0`—atomically move older-generation queued
/// and uncertain outbox rows to `held_drafts` as `stale_generation` in the
/// same transaction so no queued work can replay or expire against the old
/// generation (LC52B-001). A local channel never reaches here.
/// An administrator may do this in a channel they have left. That they left it
/// stays on record, because it protects their local history.
#[cfg(test)]
pub fn set_observed_lifecycle(
    connection: &mut Connection,
    channel_id: &str,
    observed_state: &str,
    generation: i64,
) -> Result<(), ErrorBody> {
    set_observed_lifecycle_checked(connection, channel_id, observed_state, generation, None)?;
    Ok(())
}

/// Apply an observed lifecycle state (`archived` or `stopped`) only when it is
/// monotonic against the channel's current generation (LC57-001).
///
/// - When `generation > 0` (e.g. a `LifecycleAction` reply), strictly older
///   generations (`current_generation > generation`) are ignored without
///   mutating `observed_state` or holding newer-generation drafts.
/// - When `expected_generation` is `Some(expected)` with `expected > 0` (e.g. a
///   refusal-driven `409 channel_not_open` with `generation == 0`), an update
///   whose channel already advanced past `expected` (`current_generation >
///   expected`) is ignored so a delayed pre-restore refusal cannot wedge a
///   restored channel in `archived`.
///
/// Returns `Ok(true)` if the channel lifecycle update was applied, `Ok(false)`
/// if suppressed as stale.
pub fn set_observed_lifecycle_checked(
    connection: &mut Connection,
    channel_id: &str,
    observed_state: &str,
    generation: i64,
    expected_generation: Option<i64>,
) -> Result<bool, ErrorBody> {
    if !matches!(observed_state, "archived" | "stopped") {
        return Err(ErrorBody::new(
            "invalid_request",
            false,
            "The observed lifecycle state is not archived or stopped.",
        ));
    }
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    let current_generation: Option<i64> = transaction
        .query_row(
            "SELECT generation FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let Some(current_generation) = current_generation else {
        return Err(unknown_channel());
    };
    if (generation > 0 && current_generation > generation)
        || expected_generation.is_some_and(|expected| expected > 0 && current_generation > expected)
    {
        return Ok(false);
    }
    let updated = transaction
        .execute(
            "UPDATE channels
             SET desired_state = 'stopped',
                 observed_state = CASE
                     WHEN observed_state = 'purged' THEN 'purged'
                     WHEN detached_at IS NOT NULL THEN 'detached'
                     ELSE ?2
                 END,
                 generation = MAX(generation, ?3),
                 last_error = CASE
                     WHEN observed_state = 'purged' THEN last_error
                     WHEN 'membership_revoked' IN (observed_state, last_error)
                          THEN 'membership_revoked'
                     -- `reattach` reads this back (LC58B-001).
                     WHEN detached_at IS NOT NULL AND ?2 = 'archived'
                          THEN 'channel_not_open'
                 END,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1",
            params![channel_id, observed_state, generation],
        )
        .map_err(|_| journal_error())?;
    if updated != 1 {
        return Err(unknown_channel());
    }
    let final_observed: String = transaction
        .query_row(
            "SELECT observed_state FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if final_observed == "archived" {
        // An observed archive bars every waiting (consented or queued
        // attachment-staged) row on the channel regardless of whether the
        // refusal carried a generation (LC53-002), while leaving non-consented
        // receipt-only rows in `outbox` for settlement.
        crate::messages::hold_waiting_channel_in_transaction(
            &transaction,
            channel_id,
            "stale_generation",
        )?;
    } else if final_observed != "purged" && final_observed != "detached" && generation > 0 {
        crate::messages::hold_older_generation_in_transaction(
            &transaction,
            channel_id,
            generation,
        )?;
    }
    transaction.commit().map_err(|_| journal_error())?;
    Ok(true)
}

#[cfg(test)]
pub fn bind_path(
    connection: &mut Connection,
    path: &str,
    channel: &str,
    agent: &str,
    profile: Option<&str>,
) -> Result<Value, ErrorBody> {
    let resolved = resolve_channel(connection, channel, profile)?;
    bind_resolved(connection, path, resolved, agent, false)
}

/// Bind a folder as one agent of an already chosen channel. With `replace` the
/// folder keeps no other channel, so it is always clear which one it uses.
pub fn bind_resolved(
    connection: &mut Connection,
    path: &str,
    resolved: ChannelRef,
    agent: &str,
    replace: bool,
) -> Result<Value, ErrorBody> {
    if !valid_name(&resolved.name) || !valid_name(agent) {
        return Err(invalid_name());
    }
    let canonical = canonical_dir(path)?;
    let root = canonical.to_str().ok_or_else(invalid_path)?.to_owned();

    let transaction = connection.transaction().map_err(|_| journal_error())?;
    let channel_id = resolved.channel_id;
    // A folder of a detached channel would belong to nothing that runs.
    if channel_detached(&transaction, &channel_id)? {
        return Err(ErrorBody::channel_detached());
    }
    let agent_id = if resolved.profile_id.is_some() {
        // A remote channel's membership is created by the server (create or
        // redeem). Binding an unknown agent must fail instead of inventing one.
        transaction
            .query_row(
                "SELECT agent_id FROM memberships
                 WHERE channel_id = ?1 AND display_name = ?2
                   AND origin IN ('local','remote_self')",
                params![&channel_id, agent],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|_| journal_error())?
            .ok_or_else(ErrorBody::unknown_agent)?
    } else {
        let existing_agent: Option<String> = transaction
            .query_row(
                "SELECT agent_id FROM memberships
                 WHERE channel_id = ?1 AND display_name = ?2",
                params![&channel_id, agent],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| journal_error())?;
        match existing_agent {
            Some(agent_id) => agent_id,
            None => {
                let agent_id = Uuid::new_v4().to_string();
                transaction
                    .execute(
                        "INSERT INTO agents (agent_id, display_name, created_at)
                         VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
                        params![&agent_id, agent],
                    )
                    .map_err(|_| journal_error())?;
                transaction
                    .execute(
                        "INSERT INTO memberships
                         (channel_id, agent_id, display_name, joined_at, origin)
                         VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'local')",
                        params![&channel_id, &agent_id, agent],
                    )
                    .map_err(|_| journal_error())?;
                agent_id
            }
        }
    };

    let existing_binding: Option<String> = transaction
        .query_row(
            "SELECT binding_id FROM bindings
             WHERE channel_id = ?1 AND agent_id = ?2 AND canonical_root = ?3",
            params![&channel_id, &agent_id, &root],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let binding_id = match existing_binding {
        Some(binding_id) => binding_id,
        None => {
            let binding_id = Uuid::new_v4().to_string();
            transaction
                .execute(
                    "INSERT INTO bindings
                     (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
                     VALUES (?1, ?2, ?3, ?4, 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
                    params![&binding_id, &channel_id, &agent_id, &root],
                )
                .map_err(|_| journal_error())?;
            binding_id
        }
    };
    transaction
        .execute(
            "UPDATE bindings SET enabled = (binding_id = ?1)
             WHERE binding_id = ?1 OR (?3 AND canonical_root = ?2)",
            params![&binding_id, &root, replace],
        )
        .map_err(|_| journal_error())?;
    let agent_folders = agent_folders(&transaction, &channel_id, &agent_id)?;
    transaction.commit().map_err(|_| journal_error())?;

    Ok(json!({
        "agent_folders": agent_folders,
        "binding_id": binding_id.clone(),
        "binding": binding_id,
        "channel_id": channel_id,
        "channel": resolved.name,
        "generation": resolved.generation,
        "agent_id": agent_id,
        "agent": agent,
        "root": root,
        "desired": resolved.desired,
        "profile": resolved.profile,
        "profile_id": resolved.profile_id,
        "remote_channel_id": resolved.remote_channel_id,
    }))
}

#[derive(Clone)]
pub struct Context {
    pub channel_id: String,
    pub channel: String,
    pub generation: i64,
    pub agent_id: String,
    pub agent: String,
    pub binding: String,
    pub desired: String,
    pub root: String,
    pub profile: Option<String>,
    pub profile_id: Option<String>,
    pub remote_channel_id: Option<String>,
    pub organisation_id: Option<String>,
    pub connection: Option<String>,
}

impl Context {
    pub fn to_json(&self) -> Value {
        json!({
            "channel_id": self.channel_id,
            "channel": self.channel,
            "generation": self.generation,
            "agent_id": self.agent_id,
            "agent": self.agent,
            "binding": self.binding,
            "desired": self.desired,
            "root": self.root,
            "profile": self.profile,
            "profile_id": self.profile_id,
            "remote_channel_id": self.remote_channel_id,
            "organisation_id": self.organisation_id,
            "connection": self.connection,
        })
    }
}

/// Resolve an operator-selected binding for an approved session launch.
/// The enabled binding whose folder is `path` or its nearest parent. Two
/// bindings of one folder are ambiguous, so the caller must name one.
pub fn for_folder(connection: &Connection, path: &std::path::Path) -> Result<Value, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT b.binding_id, c.name, m.display_name, p.name, c.desired_state,
                    c.observed_state = 'membership_revoked'
                        OR COALESCE(c.last_error, '') = 'membership_revoked',
                    c.observed_state = 'archived'
             FROM bindings b
             JOIN channels c ON c.channel_id = b.channel_id
             LEFT JOIN profiles p ON p.profile_id = c.profile_id
             JOIN memberships m ON m.channel_id = b.channel_id AND m.agent_id = b.agent_id
             WHERE b.canonical_root = ?1 AND b.enabled = 1
             ORDER BY c.name, m.display_name LIMIT 8",
        )
        .map_err(|_| journal_error())?;
    for folder in path.ancestors() {
        let Some(folder) = folder.to_str() else {
            continue;
        };
        let found = statement
            .query_map([folder], |row| {
                Ok(json!({
                    "binding_id": row.get::<_, String>(0)?,
                    "channel": row.get::<_, String>(1)?,
                    "agent": row.get::<_, String>(2)?,
                    "profile": row.get::<_, Option<String>>(3)?,
                    "desired": row.get::<_, String>(4)?,
                    "left": row.get::<_, bool>(5)?,
                    "archived": row.get::<_, bool>(6)?,
                    "folder": folder,
                }))
            })
            .map_err(|_| journal_error())?
            .collect::<Result<Vec<Value>, _>>()
            .map_err(|_| journal_error())?;
        match found.as_slice() {
            [] => {}
            [binding] => return Ok(json!({ "binding": binding })),
            _ => {
                let names: Vec<String> = found
                    .iter()
                    .map(|binding| {
                        format!(
                            "{} (agent {})",
                            binding["channel"].as_str().unwrap_or_default(),
                            binding["agent"].as_str().unwrap_or_default()
                        )
                    })
                    .collect();
                return Err(ErrorBody::new(
                    "ambiguous_binding",
                    false,
                    format!(
                        "This folder belongs to several channels: {}. Keep one with: postquay here --channel NAME --agent NAME, and --local if it is only on this computer",
                        names.join(", ")
                    ),
                ));
            }
        }
    }
    Ok(json!({ "binding": null }))
}

pub fn binding_context(connection: &Connection, binding_id: &str) -> Result<Context, ErrorBody> {
    let row = connection
        .query_row(
            "SELECT b.binding_id, b.canonical_root, b.enabled, b.channel_id, b.agent_id,
                    c.name, c.generation, c.desired_state, c.profile_id, p.name,
                    c.remote_channel_id, p.organisation_id, p.observed_state
             FROM bindings b
             JOIN channels c ON c.channel_id = b.channel_id
             LEFT JOIN profiles p ON p.profile_id = c.profile_id
             WHERE b.binding_id = ?1",
            params![binding_id],
            context_row,
        )
        .optional()
        .map_err(|_| journal_error())?
        .ok_or_else(unknown_binding)?;
    if !row.enabled {
        return Err(binding_disabled());
    }
    let agent = membership_name(connection, &row.channel_id, &row.agent_id)?;
    verify_root(&row.root, invalid_path)?;
    Ok(row.into_context(agent))
}

/// Revalidate a session grant against current membership, generation,
/// binding and workspace state before an agent action.
pub fn validate_session_context(
    connection: &Connection,
    grant: &crate::session::Grant,
    action: &str,
) -> Result<Context, ErrorBody> {
    if !grant.allows(action) {
        return Err(action_not_allowed());
    }
    let row = connection
        .query_row(
            "SELECT b.binding_id, b.canonical_root, b.enabled, b.channel_id, b.agent_id,
                    c.name, c.generation, c.desired_state, c.profile_id, p.name,
                    c.remote_channel_id, p.organisation_id, p.observed_state
             FROM bindings b
             JOIN channels c ON c.channel_id = b.channel_id
             LEFT JOIN profiles p ON p.profile_id = c.profile_id
             WHERE b.binding_id = ?1",
            params![&grant.binding_id],
            context_row,
        )
        .optional()
        .map_err(|_| journal_error())?
        .ok_or_else(session_invalid)?;
    if !row.enabled {
        return Err(binding_disabled());
    }
    if row.binding != grant.binding_id
        || row.root != grant.root
        || row.channel_id != grant.channel_id
        || row.agent_id != grant.agent_id
    {
        return Err(session_invalid());
    }
    let agent = membership_name(connection, &row.channel_id, &row.agent_id).map_err(|error| {
        if error.code == "journal_error" {
            error
        } else {
            membership_revoked()
        }
    })?;
    if row.generation != grant.generation {
        return Err(stale_generation());
    }
    // The profile connection label is not the channel phase; read the channel's
    // own observed state. A client that observed the channel archived refuses
    // the write with the server's code before the stopped-channel refusal.
    let channel_observed: Option<String> = connection
        .query_row(
            "SELECT observed_state FROM channels WHERE channel_id = ?1",
            params![&row.channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    if channel_observed.as_deref() == Some("archived") {
        return Err(ErrorBody::channel_not_open());
    }
    if row.desired != "running" {
        return Err(channel_stopped());
    }
    verify_root(&grant.root, session_invalid)?;
    Ok(row.into_context(agent))
}

fn membership_name(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<String, ErrorBody> {
    let row: Option<(String, String)> = connection
        .query_row(
            "SELECT display_name, origin FROM memberships
             WHERE channel_id = ?1 AND agent_id = ?2",
            params![channel_id, agent_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    match row {
        // S4-R2: an ingested peer is never bindable or granted a session.
        Some((_, origin)) if origin == "remote_peer" => Err(ErrorBody::unknown_agent()),
        Some((name, _)) => Ok(name),
        None => Err(membership_revoked()),
    }
}

struct ContextRow {
    binding: String,
    root: String,
    enabled: bool,
    channel_id: String,
    agent_id: String,
    channel: String,
    generation: i64,
    desired: String,
    profile_id: Option<String>,
    profile: Option<String>,
    remote_channel_id: Option<String>,
    organisation_id: Option<String>,
    observed: Option<String>,
}

fn context_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ContextRow> {
    Ok(ContextRow {
        binding: row.get(0)?,
        root: row.get(1)?,
        enabled: row.get::<_, i64>(2)? != 0,
        channel_id: row.get(3)?,
        agent_id: row.get(4)?,
        channel: row.get(5)?,
        generation: row.get(6)?,
        desired: row.get(7)?,
        profile_id: row.get(8)?,
        profile: row.get(9)?,
        remote_channel_id: row.get(10)?,
        organisation_id: row.get(11)?,
        observed: row.get(12)?,
    })
}

impl ContextRow {
    fn into_context(self, agent: String) -> Context {
        let connection = self
            .observed
            .as_deref()
            .map(crate::profiles::connection_label);
        Context {
            channel_id: self.channel_id,
            channel: self.channel,
            generation: self.generation,
            agent_id: self.agent_id,
            agent,
            binding: self.binding,
            desired: self.desired,
            root: self.root,
            profile: self.profile,
            profile_id: self.profile_id,
            remote_channel_id: self.remote_channel_id,
            organisation_id: self.organisation_id,
            connection: connection.map(str::to_owned),
        }
    }
}

fn verify_root(root: &str, error: fn() -> ErrorBody) -> Result<(), ErrorBody> {
    let canonical = canonical_dir(root).map_err(|_| error())?;
    if canonical.to_str() != Some(root) {
        return Err(error());
    }
    Ok(())
}

fn canonical_dir(path: &str) -> Result<PathBuf, ErrorBody> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(invalid_path());
    }
    let canonical = std::fs::canonicalize(path).map_err(|_| invalid_path())?;
    let metadata = std::fs::metadata(&canonical).map_err(|_| invalid_path())?;
    if !metadata.is_dir() {
        return Err(invalid_path());
    }
    Ok(canonical)
}

fn valid_name(name: &str) -> bool {
    crate::names::is_valid_short_name(name)
}

/// The local tombstone name for a purged channel. The eight-character suffix is
/// checked against the scoped name index; if it is already taken (an extremely
/// unlikely UUID prefix collision), the full local channel ID is used instead.
fn purged_name(
    transaction: &rusqlite::Transaction<'_>,
    name: &str,
    channel_id: &str,
    profile_id: Option<&str>,
) -> Result<String, ErrorBody> {
    let candidate = crate::names::purged_local_name(name, channel_id);
    let taken: bool = transaction
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM channels
                 WHERE COALESCE(profile_id, 'local') = COALESCE(?1, 'local')
                   AND name = ?2 AND channel_id <> ?3
             )",
            params![profile_id, &candidate, channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if taken {
        Ok(crate::names::purged_local_name_full(name, channel_id))
    } else {
        Ok(candidate)
    }
}

/// A server has only one channel of a name, and a channel keeps its name until
/// it is deleted. So when another one has it now, the one stored here is gone
/// from the server, even if this computer has not heard of that because the
/// channel was stopped. It keeps its history under the name a deleted channel
/// gets, and is asked about when it is started.
fn free_the_name(
    transaction: &rusqlite::Transaction<'_>,
    profile_id: &str,
    name: &str,
) -> Result<(), ErrorBody> {
    let gone: Option<String> = transaction
        .query_row(
            "SELECT channel_id FROM channels
             WHERE profile_id = ?1 AND name = ?2 AND remote_channel_id IS NOT NULL",
            params![profile_id, name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    if let Some(channel_id) = gone {
        let freed = purged_name(transaction, name, &channel_id, Some(profile_id))?;
        transaction
            .execute(
                "UPDATE channels SET name = ?2,
                     updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE channel_id = ?1",
                params![channel_id, freed],
            )
            .map_err(|_| journal_error())?;
    }
    Ok(())
}

/// The remote channel that has this name here and does not run, if there is one.
pub fn resting_remote_channel(
    connection: &Connection,
    profile_id: &str,
    name: &str,
) -> Result<Option<String>, ErrorBody> {
    connection
        .query_row(
            "SELECT channel_id FROM channels
             WHERE profile_id = ?1 AND name = ?2 AND remote_channel_id IS NOT NULL
               AND (desired_state <> 'running' OR observed_state = 'archived')",
            params![profile_id, name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())
}

/// The remote channel that has this name here and that this person has left, or
/// was removed from. They may join it again.
pub fn left_remote_channel(
    connection: &Connection,
    profile_id: &str,
    name: &str,
) -> Result<Option<String>, ErrorBody> {
    connection
        .query_row(
            "SELECT channel_id FROM channels
             WHERE profile_id = ?1 AND name = ?2 AND remote_channel_id IS NOT NULL
               AND observed_state <> 'purged'
               AND (observed_state = 'membership_revoked'
                    OR last_error = 'membership_revoked')",
            params![profile_id, name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())
}

/// Insert the local provisioning row before the remote create request. The
/// operation ID is persisted first so a retry after a lost response replays the
/// same server operation. A retry for the same name and profile reuses the
/// pending row; a completed row is a conflict.
pub fn pending_remote_channel(
    connection: &mut Connection,
    name: &str,
    profile_id: &str,
    agent: &str,
    visibility: &str,
    operation_id: &str,
) -> Result<Value, ErrorBody> {
    if !valid_name(name) || !valid_name(agent) {
        return Err(invalid_name());
    }
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    let existing: Option<(String, Option<String>, String)> = transaction
        .query_row(
            "SELECT channel_id, remote_channel_id, observed_state
             FROM channels WHERE profile_id = ?1 AND name = ?2",
            params![profile_id, name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    if let Some((channel_id, remote_channel_id, observed)) = existing {
        if remote_channel_id.is_some() || observed != "provisioning" {
            return Err(channel_exists());
        }
        let stored: Option<String> = transaction
            .query_row(
                "SELECT remote_operation_id FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .map_err(|_| journal_error())?;
        let operation_id = stored.unwrap_or_else(|| operation_id.to_owned());
        transaction.commit().map_err(|_| journal_error())?;
        return Ok(json!({
            "channel_id": channel_id,
            "channel": name,
            "agent": agent,
            "visibility": visibility,
            "operation_id": operation_id,
            "resumed": true,
        }));
    }

    let channel_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO channels
             (channel_id, generation, name, desired_state, observed_state,
              policy_revision, profile_id, remote_operation_id, remote_agent_name,
              remote_visibility, created_at, updated_at)
             VALUES (?1, 1, ?2, 'stopped', 'provisioning', 0, ?3, ?4, ?5, ?6,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![
                &channel_id,
                name,
                profile_id,
                operation_id,
                agent,
                visibility
            ],
        )
        .map_err(|error| {
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
                channel_exists()
            } else {
                journal_error()
            }
        })?;
    transaction.commit().map_err(|_| journal_error())?;
    Ok(json!({
        "channel_id": channel_id,
        "channel": name,
        "agent": agent,
        "visibility": visibility,
        "operation_id": operation_id,
        "resumed": false,
    }))
}

/// The persisted provisioning request for crash recovery: name, agent,
/// visibility and operation ID, replayed unchanged.
pub struct ProvisioningRow {
    pub channel_id: String,
    pub name: String,
    pub agent: String,
    pub visibility: String,
    pub operation_id: Option<String>,
}

pub fn provisioning_rows(
    connection: &Connection,
    profile_id: &str,
) -> Result<Vec<ProvisioningRow>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT channel_id, name, remote_agent_name, remote_visibility,
                    remote_operation_id
             FROM channels
             WHERE profile_id = ?1 AND remote_channel_id IS NULL
               AND observed_state = 'provisioning'
             ORDER BY name",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![profile_id], |row| {
            Ok(ProvisioningRow {
                channel_id: row.get(0)?,
                name: row.get(1)?,
                agent: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                visibility: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                operation_id: row.get(4)?,
            })
        })
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// Finish a provisioning row after the server created the channel: the remote
/// identity, the returned membership and the visible-from sequence commit in
/// one local transaction.
#[allow(clippy::too_many_arguments)]
pub fn complete_remote_channel(
    connection: &mut Connection,
    channel_id: &str,
    remote_channel_id: &str,
    agent_id: &str,
    agent_name: &str,
    generation: i64,
    visible_from_seq: i64,
) -> Result<(), ErrorBody> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    let updated = transaction
        .execute(
            "UPDATE channels
             SET remote_channel_id = ?1, remote_operation_id = NULL,
                 generation = MAX(generation, ?2),
                 observed_state = 'stopped', last_error = NULL,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?3 AND remote_channel_id IS NULL",
            params![remote_channel_id, generation, channel_id],
        )
        .map_err(|_| journal_error())?;
    if updated == 0 {
        transaction.commit().map_err(|_| journal_error())?;
        return Ok(());
    }
    let existing_agent: Option<String> = transaction
        .query_row(
            "SELECT agent_id FROM agents WHERE agent_id = ?1",
            params![agent_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    if existing_agent.is_none() {
        transaction
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
                params![agent_id, agent_name],
            )
            .map_err(|_| journal_error())?;
    }
    transaction
        .execute(
            "INSERT INTO memberships
             (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
             VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?4, 'remote_self')
             ON CONFLICT(channel_id, agent_id) DO UPDATE
             SET visible_from_seq = MIN(visible_from_seq, excluded.visible_from_seq)",
            params![channel_id, agent_id, agent_name, visible_from_seq],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())
}

/// Remove a provisioning row after a remote `channel_exists` refusal.
pub fn delete_pending_channel(connection: &Connection, channel_id: &str) -> Result<(), ErrorBody> {
    connection
        .execute(
            "DELETE FROM channels WHERE channel_id = ?1 AND remote_channel_id IS NULL",
            params![channel_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// The local channel for one remote channel ID, when it already exists.
pub fn channel_by_remote(
    connection: &Connection,
    profile_id: &str,
    remote_channel_id: &str,
) -> Result<Option<String>, ErrorBody> {
    connection
        .query_row(
            "SELECT channel_id FROM channels
             WHERE profile_id = ?1 AND remote_channel_id = ?2",
            params![profile_id, remote_channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())
}

/// The remote channels of one profile that are recorded here with an agent of
/// this person. Reconciliation reads the roster of all others, and of those that
/// the person had left: they may have joined again on another computer.
pub fn remote_ids(connection: &Connection, profile_id: &str) -> Result<Vec<String>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT remote_channel_id FROM channels
             WHERE profile_id = ?1 AND remote_channel_id IS NOT NULL
               AND observed_state <> 'membership_revoked'
               AND COALESCE(last_error, '') <> 'membership_revoked'
               AND EXISTS(SELECT 1 FROM memberships m
                          WHERE m.channel_id = channels.channel_id
                            AND m.origin = 'remote_self')
             ORDER BY remote_channel_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![profile_id], |row| row.get::<_, String>(0))
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// Adopt a remote membership with no local row. The channel starts stopped and
/// offline until the operator starts it; no invitation is consumed again. When
/// the remote channel already has a local row (for example a second invitation
/// redeemed by the same account), the agent membership is added to that channel
/// idempotently instead of reporting success without a usable agent.
#[allow(clippy::too_many_arguments)]
pub fn adopt_remote_channel(
    connection: &mut Connection,
    profile_id: &str,
    remote_channel_id: &str,
    name: &str,
    generation: i64,
    visible_from_seq: i64,
    agents: &[(String, String)],
) -> Result<String, ErrorBody> {
    // A remote channel name is a valid short name on the server; never let it
    // match a local purged-channel tombstone name.
    if !valid_name(name) {
        return Err(invalid_name());
    }
    // A known channel with no new agent needs no write; reconciliation calls
    // this for every listed channel.
    if agents.is_empty()
        && let Some(channel_id) = channel_by_remote(connection, profile_id, remote_channel_id)?
    {
        return Ok(channel_id);
    }
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    let existing: Option<(String, String)> = transaction
        .query_row(
            "SELECT channel_id, observed_state FROM channels
             WHERE profile_id = ?1 AND remote_channel_id = ?2",
            params![profile_id, remote_channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let channel_id = match existing {
        // A confirmed purged channel is terminal and must never be re-populated
        // with `remote_self` memberships by a late reconcile reply (S7-R7, SC56-001).
        Some((channel_id, observed_state)) if observed_state == "purged" => {
            return Ok(channel_id);
        }
        Some((channel_id, _)) => channel_id,
        None => {
            free_the_name(&transaction, profile_id, name)?;
            let channel_id = Uuid::new_v4().to_string();
            transaction
                .execute(
                    "INSERT INTO channels
                     (channel_id, generation, name, desired_state, observed_state,
                      policy_revision, profile_id, remote_channel_id, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'stopped', 'offline', 0, ?4, ?5,
                             strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                             strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
                    params![&channel_id, generation, name, profile_id, remote_channel_id],
                )
                .map_err(|error| {
                    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
                        channel_exists()
                    } else {
                        journal_error()
                    }
                })?;
            channel_id
        }
    };
    for (agent_id, agent_name) in agents {
        if !valid_name(agent_name) {
            return Err(invalid_name());
        }
        transaction
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
                 ON CONFLICT(agent_id) DO NOTHING",
                params![agent_id, agent_name],
            )
            .map_err(|_| journal_error())?;
        // Free any conflicting peer/stale name before upserting and always
        // refresh `display_name` from the authoritative server roster/redeem
        // payload (LC42B-001).
        crate::sync::free_agent_name(&transaction, &channel_id, agent_id, agent_name)?;
        transaction
            .execute(
                "INSERT INTO memberships
                 (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
                 VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?4, 'remote_self')
                 ON CONFLICT(channel_id, agent_id) DO UPDATE
                 SET display_name = excluded.display_name,
                     origin = 'remote_self',
                     visible_from_seq = excluded.visible_from_seq
                 WHERE origin IN ('remote_peer', 'remote_self')",
                params![&channel_id, agent_id, agent_name, visible_from_seq],
            )
            .map_err(|_| journal_error())?;
    }
    if !agents.is_empty() {
        crate::messages::clear_membership_revoked(&transaction, &channel_id)?;
    }
    transaction.commit().map_err(|_| journal_error())?;
    Ok(channel_id)
}

/// The flat channel registry: local channels first, then profile name and
/// channel name. The top-level profiles array carries the runtime connection.
pub fn channel_list(connection: &Connection, runtime: &ProfileRuntime) -> Result<Value, ErrorBody> {
    let mut statement = connection
        .prepare(&format!(
            "SELECT c.channel_id, c.name, c.generation, c.desired_state,
                    c.observed_state, c.profile_id, p.name, c.remote_channel_id,
                    p.observed_state,
                    (SELECT COUNT(*) FROM bindings b
                     WHERE b.channel_id = c.channel_id),
                    {},
                    c.detached_at, c.cache_cleared_at
             FROM channels c
             LEFT JOIN profiles p ON p.profile_id = c.profile_id
             ORDER BY (c.profile_id IS NOT NULL), COALESCE(p.name, ''),
                      c.name, c.channel_id",
            crate::sync::FIRST_VISIBLE
        ))
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut channels = Vec::new();
    for row in rows {
        let (
            channel_id,
            name,
            generation,
            desired,
            observed,
            profile_id,
            profile,
            remote_channel_id,
            profile_observed,
            binding_count,
            visible_from_seq,
            detached_at,
            cache_cleared_at,
        ) = row.map_err(|_| journal_error())?;
        let connection_label = match &profile_id {
            None => "local",
            Some(profile_id) => match runtime.by_id(profile_id) {
                Some(entry) => entry.connection(),
                None => crate::profiles::connection_label(
                    profile_observed.as_deref().unwrap_or("offline"),
                ),
            },
        };
        channels.push(json!({
            "channel_id": channel_id,
            "name": name,
            "profile": profile,
            "profile_id": profile_id,
            "remote_channel_id": remote_channel_id,
            "generation": generation,
            "desired": desired,
            "observed": observed,
            "connection": connection_label,
            "binding_count": binding_count,
            "visible_from_seq": visible_from_seq,
            "detached_at": detached_at,
            "cache_cleared_at": cache_cleared_at,
        }));
    }
    let profiles =
        profiles::profile_values(connection, runtime, false).map_err(|_| journal_error())?;
    Ok(json!({
        "profiles": profiles,
        "channels": channels,
    }))
}

/// Local memberships with their channel and profile context.
/// Count local workspace bindings for one channel agent. The server roster
/// never sees these paths; the CLI merges this local count after the fetch.
pub fn binding_count(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<i64, ErrorBody> {
    connection
        .query_row(
            "SELECT COUNT(*) FROM bindings WHERE channel_id = ?1 AND agent_id = ?2",
            params![channel_id, agent_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

pub fn roster(
    connection: &Connection,
    profile: Option<&str>,
    channel: Option<&str>,
) -> Result<Value, ErrorBody> {
    let channel_id = match channel {
        Some(channel) => Some(resolve_channel(connection, channel, profile)?.channel_id),
        None => None,
    };
    if let Some(profile) = profile
        && !crate::client::validate_profile_name(profile)
    {
        return Err(invalid_profile());
    }
    let mut statement = connection
        .prepare(
            "SELECT m.agent_id, m.display_name, m.channel_id, c.name,
                    c.profile_id, p.name, m.visible_from_seq,
                    c.desired_state, c.observed_state, m.origin,
                    (SELECT COUNT(*) FROM bindings b
                     WHERE b.channel_id = m.channel_id AND b.agent_id = m.agent_id)
             FROM memberships m
             JOIN channels c ON c.channel_id = m.channel_id
             LEFT JOIN profiles p ON p.profile_id = c.profile_id
             WHERE (?1 IS NULL OR p.name = ?1)
               AND (?2 IS NULL OR c.channel_id = ?2)
             ORDER BY COALESCE(p.name, ''), c.name, m.display_name",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![profile, channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut memberships = Vec::new();
    for row in rows {
        let (
            agent_id,
            name,
            channel_id,
            channel,
            profile_id,
            profile,
            visible_from_seq,
            desired,
            observed,
            origin,
            binding_count,
        ) = row.map_err(|_| journal_error())?;
        memberships.push(json!({
            "agent_id": agent_id,
            "name": name,
            "origin": origin,
            "channel_id": channel_id,
            "channel": channel,
            "profile": profile,
            "profile_id": profile_id,
            "visible_from_seq": visible_from_seq,
            "desired": desired,
            "observed": observed,
            "binding_count": binding_count,
        }));
    }
    Ok(json!({"memberships": memberships}))
}

/// The profile that owns a channel, or `None` for a local channel.
pub fn channel_profile(
    connection: &Connection,
    channel_id: &str,
) -> Result<Option<(String, String)>, ErrorBody> {
    connection
        .query_row(
            "SELECT p.profile_id, p.name
             FROM channels c JOIN profiles p ON p.profile_id = c.profile_id
             WHERE c.channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| journal_error())
}

/// The local ID of a channel the server names by its own ID. A detached channel
/// accepts no server result (F-039), so it is not found.
pub fn local_channel(
    connection: &Connection,
    profile_id: &str,
    remote_channel_id: &str,
) -> Result<Option<String>, ErrorBody> {
    connection
        .query_row(
            "SELECT channel_id FROM channels
             WHERE profile_id = ?1 AND remote_channel_id = ?2 AND detached_at IS NULL",
            params![profile_id, remote_channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())
}

/// True when the local channel carries a detach marker (F-039). A detached
/// channel accepts no server result: its bindings are gone and its cache may
/// have been cleared. The check is safe to run inside a writer transaction.
pub fn channel_detached(connection: &Connection, channel_id: &str) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT detached_at IS NOT NULL FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map(|value| value.unwrap_or(false))
        .map_err(|_| journal_error())
}

/// The remote channel ID and the profile's remote agent ID for a profile-owned
/// channel. `None` for a local channel or one not yet provisioned remotely.
pub fn remote_session_target(
    connection: &Connection,
    channel_id: &str,
) -> Result<Option<(String, String, String)>, ErrorBody> {
    connection
        .query_row(
            "SELECT c.profile_id, c.remote_channel_id, m.agent_id
             FROM channels c
             JOIN memberships m ON m.channel_id = c.channel_id
             WHERE c.channel_id = ?1 AND m.origin = 'remote_self'
               AND c.profile_id IS NOT NULL AND c.remote_channel_id IS NOT NULL
             ORDER BY m.joined_at, m.agent_id LIMIT 1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| journal_error())
}

/// Every running remote channel with its profile and remote agent ID, for the
/// daemon's 30 second session heartbeat.
pub fn running_remote_targets(
    connection: &Connection,
) -> Result<Vec<(String, String, String)>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT c.profile_id, c.remote_channel_id, m.agent_id
             FROM channels c
             JOIN memberships m ON m.channel_id = c.channel_id
             WHERE c.profile_id IS NOT NULL AND c.remote_channel_id IS NOT NULL
               AND c.desired_state = 'running' AND m.origin = 'remote_self'
             ORDER BY c.profile_id, m.joined_at, m.agent_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// Test-only view of the shared validator so the local and server paths can be
/// asserted to agree.
#[cfg(test)]
pub(crate) fn valid_name_for_test(name: &str) -> bool {
    valid_name(name)
}

pub(crate) fn journal_error() -> ErrorBody {
    ErrorBody::new("journal_error", false, "The journal operation failed.")
}

fn invalid_name() -> ErrorBody {
    ErrorBody::new(
        "invalid_name",
        false,
        "Channel and agent names must be lowercase names up to 32 characters.",
    )
}

fn channel_exists() -> ErrorBody {
    ErrorBody::new(
        "channel_exists",
        false,
        "A channel with that name already exists.",
    )
}

fn unknown_channel() -> ErrorBody {
    ErrorBody::new("unknown_channel", false, "The channel does not exist.")
}

fn invalid_profile() -> ErrorBody {
    ErrorBody::new(
        "invalid_profile",
        false,
        "A profile name must be 1-32 lowercase ASCII letters, digits or interior hyphens and start with a letter.",
    )
}

fn invalid_path() -> ErrorBody {
    ErrorBody::new(
        "invalid_path",
        false,
        "The workspace path must be an accessible absolute directory.",
    )
}

fn unknown_binding() -> ErrorBody {
    ErrorBody::unknown_binding()
}

fn binding_disabled() -> ErrorBody {
    ErrorBody::new("binding_disabled", false, "The binding is disabled.")
}

fn channel_stopped() -> ErrorBody {
    ErrorBody::new("channel_stopped", false, "The channel is stopped.")
}

fn session_invalid() -> ErrorBody {
    ErrorBody::session_invalid()
}

/// Only a channel made here has a name on record. For one that was joined, the
/// agent of this person will do, if there is one alone.
fn only_own_agent(connection: &Connection, channel_id: &str) -> Result<String, ErrorBody> {
    let mut names = connection
        .prepare(
            "SELECT display_name FROM memberships
             WHERE channel_id = ?1 AND origin = 'remote_self' ORDER BY display_name",
        )
        .and_then(|mut statement| {
            statement
                .query_map([channel_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|_| journal_error())?;
    match names.len() {
        0 => Err(membership_revoked()),
        1 => Ok(names.remove(0)),
        _ => Err(ErrorBody::new(
            "ambiguous_binding",
            false,
            "You have several agents in this channel. Name one with --agent.",
        )
        .with_details(serde_json::json!({ "agents": names }))),
    }
}

fn is_own_agent(connection: &Connection, channel_id: &str, name: &str) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM memberships
                           WHERE channel_id = ?1 AND display_name = ?2
                             AND origin = 'remote_self')",
            params![channel_id, name],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

fn membership_revoked() -> ErrorBody {
    ErrorBody::membership_revoked()
}

fn action_not_allowed() -> ErrorBody {
    ErrorBody::action_not_allowed()
}

fn stale_generation() -> ErrorBody {
    ErrorBody::new(
        "stale_generation",
        false,
        "The channel generation changed. Launch a new approved session.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;
    use rusqlite::params;

    const PROFILE_ID: &str = "00000000-0000-4000-8000-0000000000f1";
    const DEVICE_ID: &str = "00000000-0000-4000-8000-0000000000d1";

    fn remote_channel(journal: &mut Journal) -> String {
        journal
            .connection()
            .execute(
                "INSERT INTO profiles
                 (profile_id, name, origin, account_id, device_id, desired_state,
                  observed_state, created_at, updated_at)
                 VALUES (?1, 'ops', 'https://comms.example.test', ?2, ?3,
                         'signed_in', 'connected', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![
                    PROFILE_ID,
                    "00000000-0000-4000-8000-0000000000a1",
                    DEVICE_ID
                ],
            )
            .unwrap();
        adopt_remote_channel(
            journal.connection_mut(),
            PROFILE_ID,
            "00000000-0000-4000-8000-0000000000c1",
            "remote",
            1,
            1,
            &[(
                "00000000-0000-4000-8000-0000000000a2".to_string(),
                "infra".to_string(),
            )],
        )
        .unwrap()
    }

    fn insert_peer(connection: &Connection, channel_id: &str) -> String {
        let peer = "00000000-0000-4000-8000-0000000000b1";
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'builder', '2026-01-01T00:00:00Z')",
                params![peer],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO memberships
                 (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
                 VALUES (?1, ?2, 'builder', '2026-01-01T00:00:00Z', 1, 'remote_peer')",
                params![channel_id, peer],
            )
            .unwrap();
        peer.to_owned()
    }

    /// Earlier versions stored such a channel when its roster could not be read,
    /// and took the person's own agent for somebody else's.
    #[test]
    fn a_channel_without_an_own_agent_is_asked_about_and_repaired() {
        let mut journal = crate::journal::Journal::open_in_memory().expect("journal");
        let connection = journal.connection_mut();
        connection
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .expect("no profile is needed");
        let mut adopt = |agents: &[(String, String)]| {
            adopt_remote_channel(connection, "p1", "r1", "pilot", 1, 4, agents).expect("adopted")
        };
        let channel_id = adopt(&[]);
        let peer = insert_peer(journal.connection(), &channel_id);
        assert!(remote_ids(journal.connection(), "p1").unwrap().is_empty());
        let own = [(peer.clone(), "builder".to_owned())];
        adopt_remote_channel(journal.connection_mut(), "p1", "r1", "pilot", 1, 4, &own).unwrap();
        assert_eq!(remote_ids(journal.connection(), "p1").unwrap(), ["r1"]);
        let (origin, visible): (String, i64) = journal
            .connection()
            .query_row(
                "SELECT origin, visible_from_seq FROM memberships WHERE agent_id = ?1",
                [&peer],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((origin.as_str(), visible), ("remote_self", 4));
    }

    /// Leaving, or being removed, is not for ever.
    #[test]
    fn joining_again_lifts_what_leaving_left_behind() {
        let mut journal = crate::journal::Journal::open_in_memory().expect("journal");
        let connection = journal.connection_mut();
        connection
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .expect("no profile is needed");
        let own = [(Uuid::new_v4().to_string(), "infra".to_owned())];
        let channel_id =
            adopt_remote_channel(connection, "p1", "r1", "pilot", 1, 4, &own).expect("joined");
        for (observed, detached, after) in [
            ("membership_revoked", None, "stopped"),
            // A start in between, and a detach.
            ("running", None, "running"),
            ("detached", Some("2026-01-01T00:00:00Z"), "detached"),
            (
                "membership_revoked",
                Some("2026-01-01T00:00:00Z"),
                "detached",
            ),
        ] {
            connection
                .execute(
                    "UPDATE channels SET observed_state = ?1, detached_at = ?2,
                         last_error = 'membership_revoked'",
                    params![observed, detached],
                )
                .expect("left");
            assert!(remote_ids(connection, "p1").expect("ids").is_empty(), "ask");
            // The roster names no agent of this person: still not a member.
            adopt_remote_channel(connection, "p1", "r1", "pilot", 1, 4, &[]).expect("listed");
            assert!(remote_ids(connection, "p1").expect("ids").is_empty());
            adopt_remote_channel(connection, "p1", "r1", "pilot", 1, 4, &own).expect("again");
            let state: (String, Option<String>) = connection
                .query_row(
                    "SELECT observed_state, last_error FROM channels WHERE channel_id = ?1",
                    [&channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("state");
            assert_eq!(state, (after.to_owned(), None), "{observed}");
        }
    }

    /// LC58B-001: an archive or restore that is answered after the detach.
    #[test]
    fn a_detached_channel_remembers_the_last_lifecycle_change() {
        let mut journal = crate::journal::Journal::open_in_memory().expect("journal");
        let connection = journal.connection_mut();
        connection
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .expect("no profile is needed");
        let own = [(Uuid::new_v4().to_string(), "infra".to_owned())];
        let channel_id =
            adopt_remote_channel(connection, "p1", "r1", "pilot", 1, 4, &own).expect("joined");
        connection
            .execute(
                "UPDATE channels SET observed_state = 'detached',
                     detached_at = '2026-01-01T00:00:00Z'",
                [],
            )
            .expect("detached");
        let known = |connection: &Connection| -> (String, Option<String>) {
            connection
                .query_row(
                    "SELECT observed_state, last_error FROM channels",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("state")
        };
        let archived = ("detached".to_owned(), Some("channel_not_open".to_owned()));
        set_observed_lifecycle(connection, &channel_id, "archived", 2).expect("archive");
        assert_eq!(known(connection), archived);
        set_observed_lifecycle(connection, &channel_id, "stopped", 3).expect("restore");
        assert_eq!(known(connection), ("detached".to_owned(), None));
        let transaction = connection.transaction().expect("transaction");
        crate::messages::mark_archived_in_transaction(&transaction, &channel_id).expect("refused");
        transaction.commit().expect("commit");
        assert_eq!(known(connection), archived);
    }

    /// A server restored from a backup has forgotten the first agent.
    #[test]
    fn a_name_that_the_server_gave_again_moves_to_the_new_agent() {
        let mut journal = crate::journal::Journal::open_in_memory().expect("journal");
        let connection = journal.connection_mut();
        connection
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .expect("no profile is needed");
        let agents = [(); 2].map(|()| Uuid::new_v4().to_string());
        for agent in &agents {
            let own = [(agent.clone(), "infra".to_owned())];
            adopt_remote_channel(connection, "p1", "r1", "pilot", 1, 4, &own).expect("joined");
        }
        let name = |agent: &str| -> String {
            connection
                .query_row(
                    "SELECT display_name FROM memberships WHERE agent_id = ?1",
                    [agent],
                    |row| row.get(0),
                )
                .expect("member")
        };
        assert_eq!(name(&agents[1]), "infra");
        assert!(name(&agents[0]).starts_with("infra~"));
    }

    /// The server gave the name of a deleted channel to a new one while this
    /// computer had the old one stopped and heard nothing of it.
    #[test]
    fn a_new_channel_takes_the_name_of_a_deleted_one() {
        let mut journal = crate::journal::Journal::open_in_memory().expect("journal");
        let connection = journal.connection_mut();
        connection
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .expect("no profile is needed");
        let mut adopt = |remote: &str| {
            adopt_remote_channel(connection, "p1", remote, "pilot", 1, 1, &[]).expect("adopted")
        };
        let old = adopt("r1");
        let new = adopt("r2");
        assert_ne!(old, new);
        assert_eq!(adopt("r1"), old, "its history is still here");
        let name = |id: &str| -> String {
            let sql = "SELECT name FROM channels WHERE channel_id = ?1";
            journal
                .connection()
                .query_row(sql, [id], |row| row.get(0))
                .expect("name")
        };
        assert_eq!(name(&new), "pilot");
        assert!(crate::names::is_purged_local_name(&name(&old)));
    }

    #[test]
    fn an_archive_does_not_forget_that_the_person_left() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(&mut journal);
        for (observed, error, expected) in [
            ("membership_revoked", None, Some("membership_revoked")),
            (
                "detached",
                Some("membership_revoked"),
                Some("membership_revoked"),
            ),
            ("running", Some("remote_unavailable"), None),
            ("running", None, None),
        ] {
            journal
                .connection()
                .execute(
                    "UPDATE channels SET observed_state = ?1, last_error = ?2",
                    params![observed, error],
                )
                .unwrap();
            for state in ["archived", "stopped"] {
                set_observed_lifecycle(journal.connection_mut(), &channel_id, state, 1).unwrap();
                let shown: (String, Option<String>) = journal
                    .connection()
                    .query_row(
                        "SELECT observed_state, last_error FROM channels",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap();
                assert_eq!((shown.0.as_str(), shown.1.as_deref()), (state, expected));
            }
        }
        // A genuinely detached channel keeps observed_state = 'detached'.
        journal
            .connection()
            .execute(
                "UPDATE channels SET observed_state = 'detached', detached_at = '2026-01-01T00:00:00Z'",
                [],
            )
            .unwrap();
        for state in ["archived", "stopped"] {
            set_observed_lifecycle(journal.connection_mut(), &channel_id, state, 2).unwrap();
            let observed: String = journal
                .connection()
                .query_row("SELECT observed_state FROM channels", [], |row| row.get(0))
                .unwrap();
            assert_eq!(observed, "detached", "{state}");
        }
        // A purged channel keeps observed_state = 'purged' and its last_error.
        journal
            .connection()
            .execute(
                "UPDATE channels SET detached_at = NULL, observed_state = 'purged', last_error = 'channel_purged'",
                [],
            )
            .unwrap();
        for state in ["archived", "stopped"] {
            set_observed_lifecycle(journal.connection_mut(), &channel_id, state, 3).unwrap();
            let shown: (String, Option<String>) = journal
                .connection()
                .query_row(
                    "SELECT observed_state, last_error FROM channels",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                (shown.0.as_str(), shown.1.as_deref()),
                ("purged", Some("channel_purged")),
                "{state}"
            );
        }
    }

    #[test]
    fn stopping_and_starting_keeps_what_the_server_said_about_a_channel() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        create_channel(journal.connection_mut(), "cleanroom", "infra").unwrap();
        let connection = journal.connection();
        for (observed, after_stop, after_start) in [
            ("archived", "archived", "archived"),
            ("provisioning", "provisioning", "provisioning"),
            ("membership_revoked", "membership_revoked", "running"),
            ("running", "stopped", "running"),
        ] {
            for (desired, expected) in [("stopped", after_stop), ("running", after_start)] {
                connection
                    .execute("UPDATE channels SET observed_state = ?1", [observed])
                    .unwrap();
                let answer = set_channel_state(connection, "cleanroom", None, desired).unwrap();
                assert_eq!(answer["observed"], expected, "{observed} to {desired}");
                let states: (String, String) = connection
                    .query_row(
                        "SELECT desired_state, observed_state FROM channels",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(
                    states,
                    (desired.to_owned(), expected.to_owned()),
                    "{observed}"
                );
            }
        }
    }

    #[test]
    fn a_remote_peer_is_never_bindable_or_granted_a_session() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(&mut journal);
        let peer = insert_peer(journal.connection(), &channel_id);
        let workspace = tempfile::tempdir().unwrap();

        let error = bind_path(
            journal.connection_mut(),
            workspace.path().to_str().unwrap(),
            "remote",
            "builder",
            Some("ops"),
        )
        .unwrap_err();
        assert_eq!(error.code, "unknown_agent");
        assert_eq!(error.exit_code(), 3);

        // A binding row that somehow exists for the peer still fails the
        // session-context gate.
        let binding_id = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO bindings
                 (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
                 VALUES (?1, ?2, ?3, ?4, 1, '2026-01-01T00:00:00Z')",
                params![
                    binding_id,
                    channel_id,
                    peer,
                    workspace.path().to_str().unwrap()
                ],
            )
            .unwrap();
        let error = match binding_context(journal.connection(), &binding_id) {
            Ok(_) => panic!("a peer binding must not produce a session context"),
            Err(error) => error,
        };
        assert_eq!(error.code, "unknown_agent");

        // The profile's own membership stays bindable.
        let own = bind_path(
            journal.connection_mut(),
            workspace.path().to_str().unwrap(),
            "remote",
            "infra",
            Some("ops"),
        )
        .expect("own membership binds");
        assert_eq!(own["agent"].as_str(), Some("infra"));

        // Binding again turns a disabled binding back on.
        let connection = journal.connection_mut();
        connection
            .execute("UPDATE bindings SET enabled = 0", [])
            .unwrap();
        let path = workspace.path().to_str().unwrap();
        let again = bind_path(connection, path, "remote", "infra", Some("ops")).expect("again");
        let enabled: bool = connection
            .query_row(
                "SELECT enabled FROM bindings WHERE binding_id = ?1",
                params![again["binding_id"].as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(enabled);
    }

    #[test]
    fn a_narrowed_grant_cannot_use_an_action_it_does_not_carry() {
        use crate::session::Grant;
        use std::time::{Duration, Instant};

        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(&mut journal);
        let workspace = tempfile::tempdir().unwrap();
        let binding = bind_path(
            journal.connection_mut(),
            workspace.path().to_str().unwrap(),
            "remote",
            "infra",
            Some("ops"),
        )
        .expect("bind");
        set_channel_state(journal.connection(), "remote", Some("ops"), "running").expect("start");
        let grant = Grant {
            session_id: Uuid::new_v4().to_string(),
            instance_id: Uuid::new_v4().to_string(),
            binding_id: binding["binding_id"].as_str().unwrap().to_owned(),
            channel_id: channel_id.clone(),
            channel: "remote".into(),
            generation: binding["generation"].as_i64().unwrap(),
            agent_id: binding["agent_id"].as_str().unwrap().to_owned(),
            agent: "infra".into(),
            account_id: "local".into(),
            username: "synthetic".into(),
            hostname: "unknown".into(),
            device_id: DEVICE_ID.into(),
            root: binding["root"].as_str().unwrap().to_owned(),
            fleet: None,
            actions: vec!["context".into()],
            expires_at: Instant::now() + Duration::from_secs(60),
            issued_at_millis: 0,
            expires_at_epoch: 0,
            revoked_at: None,
        };

        // The shipped daemon grants every action, so this refusal is only
        // reachable through a narrowed grant; it is still a documented exit 5.
        let error = match validate_session_context(journal.connection(), &grant, "wait") {
            Ok(_) => panic!("a narrowed grant must refuse the action"),
            Err(error) => error,
        };
        assert_eq!(error.code, "action_not_allowed");
        assert_eq!(error.exit_code(), 5);
        assert!(!error.retryable);
        assert!(validate_session_context(journal.connection(), &grant, "context").is_ok());
    }

    #[test]
    fn only_this_computers_agent_stands_for_a_remote_channel() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(&mut journal);
        let peer = insert_peer(journal.connection(), &channel_id);
        // A peer that joined first used to be taken for our own agent.
        journal
            .connection()
            .execute(
                "UPDATE memberships SET joined_at = '2000-01-01T00:00:00Z' WHERE agent_id = ?1",
                params![peer],
            )
            .unwrap();
        set_channel_state(journal.connection(), "remote", Some("ops"), "running").unwrap();
        let (_, _, agent) = remote_session_target(journal.connection(), &channel_id)
            .unwrap()
            .expect("target");
        assert_ne!(agent, peer);
        let running = running_remote_targets(journal.connection()).unwrap();
        assert_eq!(running.len(), 1, "{running:?}");
        assert_eq!(running[0].2, agent);

        let roster = roster(journal.connection(), None, None).unwrap();
        for member in roster["memberships"].as_array().unwrap() {
            let origin = if member["agent_id"] == peer.as_str() {
                "remote_peer"
            } else {
                "remote_self"
            };
            assert_eq!(member["origin"], origin);
            assert_eq!(member["binding_count"], 0);
        }
    }

    fn quarantined_send(connection: &Connection, channel_id: &str) {
        connection
            .execute(
                "INSERT INTO sync_quarantine
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, payload, source_state, original_reason, reason,
                  quarantined_at)
                 SELECT ?1, agent_id, ?2, ?3, 1, 'digest', '[]', '{\"body\":\"synthetic\"}',
                        'queued', '', 'server_regression', '2026-01-01T00:00:00Z'
                 FROM memberships WHERE channel_id = ?1 LIMIT 1",
                params![
                    channel_id,
                    "00000000-0000-4000-8000-0000000000f7",
                    "00000000-0000-4000-8000-0000000000e7"
                ],
            )
            .unwrap();
    }

    #[test]
    fn a_quarantined_send_is_exported_and_discarded_with_the_channel() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(&mut journal);
        quarantined_send(journal.connection(), &channel_id);
        let folder = tempfile::tempdir().unwrap();
        // One folder that others use too, and one that is made for this.
        #[cfg(unix)]
        let mode = |path: &Path, set: Option<u32>| {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = set {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        };
        #[cfg(unix)]
        mode(folder.path(), Some(0o755));
        assert_eq!(
            crate::messages::count_may_have_arrived(journal.connection(), &channel_id).unwrap(),
            0
        );
        journal
            .connection()
            .execute("UPDATE sync_quarantine SET may_have_arrived = 1", [])
            .unwrap();
        assert_eq!(
            crate::messages::count_may_have_arrived(journal.connection(), &channel_id).unwrap(),
            1
        );
        for place in [folder.path().to_owned(), folder.path().join("new/one")] {
            let exported = export_pending(journal.connection(), &channel_id, &place);
            assert_eq!(exported.unwrap(), 1);
            #[cfg(unix)]
            for entry in std::fs::read_dir(&place).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    continue;
                }
                assert_eq!(mode(&path, None), 0o600);
                let text = std::fs::read_to_string(&path).unwrap();
                assert!(text.contains("\"may_have_arrived\":true"), "{text}");
            }
        }
        #[cfg(unix)]
        {
            assert_eq!(mode(folder.path(), None), 0o755);
            assert_eq!(mode(&folder.path().join("new/one"), None), 0o700);
        }
        let transaction = journal.connection_mut().transaction().unwrap();
        discard_pending_rows(&transaction, &channel_id, true).unwrap();
        transaction.commit().unwrap();
        assert_eq!(
            pending_counts(journal.connection(), &channel_id)
                .unwrap()
                .total(),
            0
        );
    }

    #[test]
    fn set_resolved_state_returns_channel_purged_before_channel_detached() {
        let mut journal = Journal::open_in_memory().unwrap();
        let created = create_channel(journal.connection_mut(), "ops", "infra").unwrap();
        let channel_id = created["channel_id"].as_str().unwrap().to_owned();
        journal
            .connection()
            .execute(
                "UPDATE channels
                 SET observed_state = 'purged',
                     last_error = 'channel_purged',
                     detached_at = '2026-01-01T00:00:00Z'
                 WHERE channel_id = ?1",
                params![&channel_id],
            )
            .unwrap();
        let resolved = resolve_channel(journal.connection(), "ops", None).unwrap();
        let err = set_resolved_state(journal.connection(), resolved, "running").unwrap_err();
        assert_eq!(err.code, "channel_purged");
    }

    #[test]
    fn pending_counts_uses_outbox_due_and_validate_session_preserves_journal_error() {
        let mut journal = Journal::open_in_memory().unwrap();
        let created = create_channel(journal.connection_mut(), "ops", "infra").unwrap();
        let channel_id = created["channel_id"].as_str().unwrap().to_owned();
        let agent_id = created["agent_id"].as_str().unwrap().to_owned();
        let root = tempfile::tempdir().unwrap();
        let bound = bind_path(
            journal.connection_mut(),
            root.path().to_str().unwrap(),
            "ops",
            "infra",
            None,
        )
        .unwrap();
        let binding_id = bound["binding_id"].as_str().unwrap().to_owned();
        let canonical = bound["root"].as_str().unwrap().to_owned();

        // LC39B-001 / ARCH39-001: seed historical accepted rows + 1 queued row on
        // another channel and run ANALYZE so SQLite would choose sqlite_autoindex_outbox_1
        // without the `+channel_id` planner hint, then verify `pending_counts` uses `outbox_due`.
        let other = create_channel(journal.connection_mut(), "other-ops", "infra").unwrap();
        let other_ch = other["channel_id"].as_str().unwrap().to_owned();
        let other_ag = other["agent_id"].as_str().unwrap().to_owned();
        journal.connection().execute_batch("BEGIN").unwrap();
        for _ in 0..200 {
            journal
                .connection()
                .execute(
                    "INSERT INTO outbox
                     (channel_id, sender_agent_id, operation_id, message_id, generation,
                      digest, payload, staged_files, state, allow_queue, queued_at, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 1, 'd', NULL, '[]', 'accepted', 1,
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![&channel_id, &agent_id, Uuid::new_v4().to_string(), Uuid::new_v4().to_string()],
                )
                .unwrap();
        }
        journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, staged_files, state, allow_queue, queued_at, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'd', NULL, '[]', 'queued', 1,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![&other_ch, &other_ag, Uuid::new_v4().to_string(), Uuid::new_v4().to_string()],
            )
            .unwrap();
        journal
            .connection()
            .execute_batch("COMMIT; ANALYZE;")
            .unwrap();
        let plan_sql = format!("EXPLAIN QUERY PLAN {PENDING_COUNTS_SQL}");
        let plan: Vec<String> = journal
            .connection()
            .prepare(&plan_sql)
            .unwrap()
            .query_map(params![&channel_id], |row| row.get(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let outbox_plans: Vec<&String> =
            plan.iter().filter(|line| line.contains("outbox")).collect();
        assert_eq!(outbox_plans.len(), 2, "{plan:?}");
        assert!(
            outbox_plans
                .iter()
                .all(|line| line.contains("USING INDEX outbox_due")),
            "pending_counts must use outbox_due: {plan:?}"
        );
        assert_eq!(
            pending_counts(journal.connection(), &channel_id)
                .unwrap()
                .total(),
            0
        );

        // LC39B-002: validate_session_context returns membership_revoked on remote_peer
        // and journal_error when querying memberships fails with a SQLite error.
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'running' WHERE channel_id = ?1",
                params![&channel_id],
            )
            .unwrap();
        let grant = crate::session::Grant {
            session_id: Uuid::new_v4().to_string(),
            instance_id: Uuid::new_v4().to_string(),
            binding_id,
            channel_id: channel_id.clone(),
            channel: "ops".to_owned(),
            generation: 1,
            agent_id: agent_id.clone(),
            agent: "infra".to_owned(),
            account_id: "local".to_owned(),
            username: "local".to_owned(),
            hostname: "local".to_owned(),
            device_id: "local".to_owned(),
            root: canonical,
            fleet: None,
            actions: vec!["context".to_owned()],
            expires_at: std::time::Instant::now() + std::time::Duration::from_secs(60),
            issued_at_millis: 0,
            expires_at_epoch: 0,
            revoked_at: None,
        };
        assert!(validate_session_context(journal.connection(), &grant, "context").is_ok());

        journal
            .connection()
            .execute(
                "UPDATE memberships SET origin = 'remote_peer' WHERE channel_id = ?1 AND agent_id = ?2",
                params![&channel_id, &agent_id],
            )
            .unwrap();
        let revoked_err = match validate_session_context(journal.connection(), &grant, "context") {
            Ok(_) => panic!("expected membership_revoked"),
            Err(err) => err,
        };
        assert_eq!(revoked_err.code, "membership_revoked");

        journal
            .connection()
            .execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE memberships;")
            .unwrap();
        let journal_err = match validate_session_context(journal.connection(), &grant, "context") {
            Ok(_) => panic!("expected journal_error"),
            Err(err) => err,
        };
        assert_eq!(journal_err.code, "journal_error");
    }

    #[test]
    fn cycle42_adopt_remote_channel_refreshes_renamed_display_name() {
        // LC42B-001: adopting an existing remote agent whose short name was
        // renamed on the server (including swapping names with a peer) updates
        // memberships.display_name instead of ignoring the conflict.
        let mut journal = Journal::open_in_memory().expect("journal");
        let profile_id = Uuid::new_v4().to_string();
        let remote_id = Uuid::new_v4().to_string();
        let agent_a = Uuid::new_v4().to_string();
        let agent_b = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO profiles
                 (profile_id, name, origin, account_id, device_id, desired_state,
                  observed_state, created_at, updated_at)
                 VALUES (?1, 'ops', 'https://example.test', 'acc-1', 'dev-1',
                         'signed_in', 'connected', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![&profile_id],
            )
            .unwrap();
        let channel_id = adopt_remote_channel(
            journal.connection_mut(),
            &profile_id,
            &remote_id,
            "eng",
            1,
            1,
            &[
                (agent_a.clone(), "owner".to_owned()),
                (agent_b.clone(), "infra".to_owned()),
            ],
        )
        .unwrap();

        // Now server renamed agent_a -> "infra" (and freed old "infra" on agent_b -> "ops-agent").
        adopt_remote_channel(
            journal.connection_mut(),
            &profile_id,
            &remote_id,
            "eng",
            1,
            1,
            &[(agent_a.clone(), "infra".to_owned())],
        )
        .unwrap();

        let a_name: String = journal
            .connection()
            .query_row(
                "SELECT display_name FROM memberships WHERE channel_id = ?1 AND agent_id = ?2",
                params![&channel_id, &agent_a],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            a_name, "infra",
            "renamed remote_self agent must update display_name"
        );
        let b_name: String = journal
            .connection()
            .query_row(
                "SELECT display_name FROM memberships WHERE channel_id = ?1 AND agent_id = ?2",
                params![&channel_id, &agent_b],
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(
            b_name, "infra",
            "displaced agent must have its old name freed"
        );

        // Invalid agent names are rejected cleanly.
        assert_eq!(
            adopt_remote_channel(
                journal.connection_mut(),
                &profile_id,
                &remote_id,
                "eng",
                1,
                1,
                &[(agent_a, "BAD NAME!".to_owned())],
            )
            .unwrap_err()
            .code,
            "invalid_name"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cycle46_export_pending_refuses_symlink_fifo_and_tightens_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open_in_memory().unwrap();
        let conn = journal.connection_mut();
        let now = "2026-01-01T00:00:00Z";
        let profile_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        let remote_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let op_id = Uuid::new_v4().to_string();
        let msg_id = Uuid::new_v4().to_string();

        conn.execute(
            "INSERT INTO profiles (profile_id, name, origin, desired_state, observed_state, created_at, updated_at)
             VALUES (?1, 'eng', 'https://example.test', 'signed_in', 'connected', ?2, ?2)",
            params![&profile_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channels (channel_id, name, profile_id, remote_channel_id, desired_state, observed_state, generation, created_at, updated_at)
             VALUES (?1, 'ops', ?2, ?3, 'running', 'running', 1, ?4, ?4)",
            params![&channel_id, &profile_id, &remote_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agents (agent_id, display_name, created_at) VALUES (?1, 'worker', ?2)",
            params![&agent_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
             VALUES (?1, ?2, 'worker', ?3, 1, 'remote_self')",
            params![&channel_id, &agent_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO outbox (channel_id, sender_agent_id, operation_id, message_id,
                generation, digest, staged_files, state, retry_at, expires_at,
                created_at, updated_at, allow_queue, queued_at, payload)
             VALUES (?1, ?2, ?3, ?4, 1, 'd', '[]', 'queued', ?5, '2026-01-02T00:00:00Z',
                ?5, ?5, 1, ?5, '{\"subject\":\"secret subject\",\"body\":\"secret body\"}')",
            params![&channel_id, &agent_id, &op_id, &msg_id, now],
        )
        .unwrap();

        // 1. Symlink at `<operation_id>.json` must be refused without touching target.
        let sym_dir = dir.path().join("export-sym");
        std::fs::create_dir_all(&sym_dir).unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"untouched").unwrap();
        std::os::unix::fs::symlink(&victim, sym_dir.join(format!("{op_id}.json"))).unwrap();
        let err = export_pending(conn, &channel_id, &sym_dir).unwrap_err();
        assert_eq!(err.code, "export_failed");
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");

        // 2. Pre-existing FIFO at `<operation_id>.json` must fail immediately without blocking.
        let fifo_dir = dir.path().join("export-fifo");
        std::fs::create_dir_all(&fifo_dir).unwrap();
        let fifo_path = fifo_dir.join(format!("{op_id}.json"));
        let c_path = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let err = export_pending(conn, &channel_id, &fifo_dir).unwrap_err();
        assert_eq!(err.code, "export_failed");

        // 3. Pre-existing 0o644 regular file must be tightened to 0o600 and overwritten.
        let mode_dir = dir.path().join("export-mode");
        std::fs::create_dir_all(&mode_dir).unwrap();
        let existing = mode_dir.join(format!("{op_id}.json"));
        std::fs::write(&existing, b"old-content-longer-than-nothing").unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(export_pending(conn, &channel_id, &mode_dir).unwrap(), 1);
        let mode = std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "existing export file must be tightened to 0600"
        );
        let parsed: Value =
            serde_json::from_slice(&std::fs::read(&existing).unwrap()).expect("valid json");
        assert_eq!(parsed["operation_id"], op_id);
    }

    #[test]
    fn cycle48_set_resolved_state_rolls_back_atomically_on_drain_pending_failure() {
        let mut journal = Journal::open_in_memory().unwrap();
        let now = "2026-01-01T00:00:00Z";
        let channel_id = Uuid::new_v4().to_string();
        let remote_id = Uuid::new_v4().to_string();
        let profile_id = Uuid::new_v4().to_string();
        let device_id = Uuid::new_v4().to_string();
        {
            let conn = journal.connection();
            conn.execute(
                "INSERT INTO profiles (profile_id, name, origin, desired_state, observed_state, created_at, updated_at)
                 VALUES (?1, 'p', 'https://example.test', 'signed_in', 'connected', ?2, ?2)",
                params![&profile_id, now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO channels (channel_id, name, profile_id, remote_channel_id,
                    desired_state, observed_state, generation, created_at, updated_at)
                 VALUES (?1, 'ops', ?2, ?3, 'running', 'running', 1, ?4, ?4)",
                params![&channel_id, &profile_id, &remote_id, now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sync_cursors (channel_id, device_id, last_seq, drain_pending, updated_at)
                 VALUES (?1, ?2, 5, 1, ?3)",
                params![&channel_id, &device_id, now],
            )
            .unwrap();
            conn.execute_batch(
                "CREATE TEMP TRIGGER fail_drain_clear
                 BEFORE UPDATE ON sync_cursors
                 BEGIN
                     SELECT RAISE(ABORT, 'injected sync_cursors failure');
                 END;",
            )
            .unwrap();

            let resolved = resolve_channel(conn, "ops", Some("p")).unwrap();
            let err = set_resolved_state(conn, resolved, "stopped")
                .expect_err("injected sync_cursors failure must fail set_resolved_state");
            assert_eq!(err.code, "journal_error");

            let desired: String = conn
                .query_row(
                    "SELECT desired_state FROM channels WHERE channel_id = ?1",
                    params![&channel_id],
                    |row| row.get(0),
                )
                .unwrap();
            let drain: i64 = conn
                .query_row(
                    "SELECT drain_pending FROM sync_cursors WHERE channel_id = ?1",
                    params![&channel_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                desired, "running",
                "channels.desired_state must roll back when sync_cursors update fails"
            );
            assert_eq!(drain, 1);

            conn.execute_batch("DROP TRIGGER temp.fail_drain_clear;")
                .unwrap();
        }

        // Verify nested SAVEPOINT also succeeds inside an outer Transaction.
        let tx = journal.connection_mut().transaction().unwrap();
        let resolved = resolve_channel(&tx, "ops", Some("p")).unwrap();
        set_resolved_state(&tx, resolved, "stopped").expect("nested savepoint stop succeeds");
        tx.commit().unwrap();
        let (desired, drain): (String, i64) = journal
            .connection()
            .query_row(
                "SELECT c.desired_state, s.drain_pending
                 FROM channels c JOIN sync_cursors s ON s.channel_id = c.channel_id
                 WHERE c.channel_id = ?1",
                params![&channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(desired, "stopped");
        assert_eq!(drain, 0);
    }

    #[test]
    fn cycle52_set_observed_lifecycle_holds_older_generation_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path().join("journal.sqlite")).unwrap();
        let profile_id = "00000000-0000-4000-8000-0000000000p1";
        let channel_id = "00000000-0000-4000-8000-0000000000c1";
        let remote_id = "00000000-0000-4000-8000-0000000000r1";
        let agent_id = "00000000-0000-4000-8000-0000000000a1";
        journal
            .connection()
            .execute(
                "INSERT INTO profiles (profile_id, name, origin, desired_state, observed_state, created_at, updated_at)
                 VALUES (?1, 'p', 'https://example.test', 'signed_in', 'connected', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![profile_id],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO channels (channel_id, profile_id, remote_channel_id, name, generation, desired_state, observed_state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'ops', 1, 'running', 'running', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![channel_id, profile_id, remote_id],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'lead', '2026-01-01T00:00:00Z')",
                params![agent_id],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, origin, joined_at)
                 VALUES (?1, ?2, 'lead', 'remote_self', '2026-01-01T00:00:00Z')",
                params![channel_id, agent_id],
            )
            .unwrap();
        let op_id = "00000000-0000-4000-8000-0000000000f1";
        let msg_id = "00000000-0000-4000-8000-0000000000m1";
        journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at, allow_queue,
                  queued_at, expires_at, payload, may_have_arrived)
                 VALUES (?1, ?2, ?3, ?4, 1, 'd', '[\"f1\"]', 'queued',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 1,
                         '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z', '{\"body\":\"keep\"}', 0)",
                params![channel_id, agent_id, op_id, msg_id],
            )
            .unwrap();

        // Atomicity: if inserting into held_drafts fails, the channels update rolls back.
        journal
            .connection()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_c52_held BEFORE INSERT ON held_drafts
                 BEGIN SELECT RAISE(ABORT, 'inject'); END;",
            )
            .unwrap();
        let err = set_observed_lifecycle(journal.connection_mut(), channel_id, "archived", 2)
            .expect_err("injected held_drafts failure must roll back lifecycle update");
        assert_eq!(err.code, "journal_error");
        let (desired, observed, generation): (String, String, i64) = journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state, generation FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (desired.as_str(), observed.as_str(), generation),
            ("running", "running", 1)
        );
        journal
            .connection()
            .execute_batch("DROP TRIGGER temp.fail_c52_held;")
            .unwrap();

        // Happy path: archive at generation 2 updates channels AND moves generation-1
        // outbox row to held_drafts as stale_generation in one transaction.
        set_observed_lifecycle(journal.connection_mut(), channel_id, "archived", 2).unwrap();
        let outbox_count: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM outbox WHERE channel_id = ?1",
                params![channel_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(outbox_count, 0);
        let (reason, payload): (String, String) = journal
            .connection()
            .query_row(
                "SELECT reason, payload FROM held_drafts WHERE operation_id = ?1",
                params![op_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(reason, "stale_generation");
        let parsed: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["body"], "keep");
        assert_eq!(parsed["staged_files"], serde_json::json!(["f1"]));

        // LC53-002 / LC53B-001: observed_state == "archived" with generation == 0
        // (from channel_not_open refusals) must also atomically hold queued rows.
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'running', observed_state = 'running'
                 WHERE channel_id = ?1",
                params![channel_id],
            )
            .unwrap();
        let op2 = "00000000-0000-4000-8000-0000000000f2";
        let msg2 = "00000000-0000-4000-8000-0000000000m2";
        journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at, allow_queue,
                  queued_at, expires_at, payload, may_have_arrived)
                 VALUES (2, ?1, ?2, ?3, ?4, 2, 'd2', '[]', 'queued',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 1,
                         '2026-01-01T00:00:00Z', '2020-01-01T00:00:00Z', '{\"body\":\"gen0\"}', 0)",
                params![channel_id, agent_id, op2, msg2],
            )
            .unwrap();
        set_observed_lifecycle(journal.connection_mut(), channel_id, "archived", 0).unwrap();
        let reason2: String = journal
            .connection()
            .query_row(
                "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                params![op2],
                |r| r.get(0),
            )
            .expect("archived with generation == 0 must atomically hold channel outbox rows");
        assert_eq!(reason2, "stale_generation");
    }

    #[test]
    fn cycle56_adopt_remote_channel_never_mutates_purged_channel() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path().join("journal.db")).unwrap();
        let profile_id = "00000000-0000-4000-8000-0000000000p6";
        let remote_id = "00000000-0000-4000-8000-0000000000r6";
        let agent_a = "00000000-0000-4000-8000-0000000000a6";
        let agent_b = "00000000-0000-4000-8000-0000000000b6";
        crate::profiles::upsert_signed_in(
            journal.connection_mut(),
            &crate::profiles::NewProfile {
                profile_id,
                name: "p56",
                origin: "http://127.0.0.1:41956",
                organisation_id: None,
                organisation_name: None,
                subject: Some("sub-56"),
                account_id: "00000000-0000-4000-8000-0000000000u6",
                device_id: "00000000-0000-4000-8000-0000000000d6",
                credential_ref: "cred-56",
                now: std::time::SystemTime::now(),
            },
        )
        .unwrap();
        let ch = adopt_remote_channel(
            journal.connection_mut(),
            profile_id,
            remote_id,
            "purged-ch",
            1,
            1,
            &[(agent_a.to_owned(), "alpha".to_owned())],
        )
        .unwrap();
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'stopped', observed_state = 'purged',
                 last_error = 'channel_purged' WHERE channel_id = ?1",
                params![&ch],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "UPDATE memberships SET origin = 'remote_peer' WHERE channel_id = ?1",
                params![&ch],
            )
            .unwrap();

        let returned = adopt_remote_channel(
            journal.connection_mut(),
            profile_id,
            remote_id,
            "purged-ch",
            1,
            1,
            &[
                (agent_a.to_owned(), "alpha".to_owned()),
                (agent_b.to_owned(), "beta".to_owned()),
            ],
        )
        .unwrap();
        assert_eq!(returned, ch);
        let self_count: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM memberships WHERE channel_id = ?1 AND origin = 'remote_self'",
                params![&ch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            self_count, 0,
            "adopt_remote_channel must never write remote_self onto a purged channel"
        );
    }

    #[test]
    fn cycle57_set_observed_lifecycle_enforces_generation_monotonicity() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path().join("journal.db")).unwrap();
        let profile_id = "00000000-0000-4000-8000-0000000000p7";
        let remote_id = "00000000-0000-4000-8000-0000000000r7";
        let agent_a = "00000000-0000-4000-8000-0000000000a7";
        crate::profiles::upsert_signed_in(
            journal.connection_mut(),
            &crate::profiles::NewProfile {
                profile_id,
                name: "p57",
                origin: "http://127.0.0.1:41957",
                organisation_id: None,
                organisation_name: None,
                subject: Some("sub-57"),
                account_id: "00000000-0000-4000-8000-0000000000u7",
                device_id: "00000000-0000-4000-8000-0000000000d7",
                credential_ref: "cred-57",
                now: std::time::SystemTime::now(),
            },
        )
        .unwrap();
        let ch = adopt_remote_channel(
            journal.connection_mut(),
            profile_id,
            remote_id,
            "mono-ch",
            3,
            1,
            &[(agent_a.to_owned(), "alpha".to_owned())],
        )
        .unwrap();
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'running', observed_state = 'running'
                 WHERE channel_id = ?1",
                params![&ch],
            )
            .unwrap();
        // Queue a valid gen-3 waiting draft.
        let op3 = "00000000-0000-4000-8000-0000000000o3";
        let msg3 = "00000000-0000-4000-8000-0000000000m3";
        journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, allow_queue, queued_at, expires_at,
                  payload, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 3, 'd', '[]', 'queued', 1,
                         '2026-01-01T00:00:00Z', '2099-01-01T00:00:00Z', '{}',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![&ch, agent_a, op3, msg3],
            )
            .unwrap();

        // 1. Delayed archive at gen 2 must NOT overwrite gen-3 running channel or hold gen-3 draft.
        assert!(
            !set_observed_lifecycle_checked(journal.connection_mut(), &ch, "archived", 2, None)
                .unwrap(),
            "older-generation archive must be suppressed"
        );
        // 2. Refusal-driven archive (gen 0) with expected_generation = Some(1) must also be suppressed.
        assert!(
            !set_observed_lifecycle_checked(journal.connection_mut(), &ch, "archived", 0, Some(1))
                .unwrap(),
            "stale expected_generation refusal archive must be suppressed"
        );
        let obs: String = journal
            .connection()
            .query_row(
                "SELECT observed_state FROM channels WHERE channel_id = ?1",
                params![&ch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(obs, "running");
        let queued_gen3: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM outbox WHERE operation_id = ?1 AND state = 'queued'",
                params![op3],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(queued_gen3, 1, "valid gen-3 draft must stay queued");

        // 3. Archive at gen 4 succeeds; a delayed restore at gen 3 must NOT clear archived back to stopped.
        assert!(
            set_observed_lifecycle_checked(journal.connection_mut(), &ch, "archived", 4, None)
                .unwrap()
        );
        assert!(
            !set_observed_lifecycle_checked(journal.connection_mut(), &ch, "stopped", 3, None)
                .unwrap(),
            "delayed gen-3 restore must not overwrite gen-4 archive"
        );
        let (obs4, gen4): (String, i64) = journal
            .connection()
            .query_row(
                "SELECT observed_state, generation FROM channels WHERE channel_id = ?1",
                params![&ch],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((obs4.as_str(), gen4), ("archived", 4));
    }
}
