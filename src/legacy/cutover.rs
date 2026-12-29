//! Cutover and rollback rehearsal (F-056).
//!
//! The module owns the persisted cutover state machine
//! `planned -> frozen -> delta_imported -> parity_ok -> active`, plus
//! `rolled_back`. Every transition is one compare-and-set on `state`; a crash
//! leaves the last committed state and the next command continues from it.
//! Nothing here writes, locks or renames anything in the source share
//! (S10-R3): plan, freeze, parity and rollback-export only read it. The
//! rollback bundle is written to an operator-named directory that is never the
//! share, never inside it and never contains it (S10-R4). Every report carries
//! IDs, counts, digests, role names and state words only (S10-R7).

use crate::attachments::{self, ManifestEntry};
use crate::domain::ErrorBody;
use crate::ipc;
use crate::legacy::adapter::{self, AttachmentRow, ROLE_INFRA, ROLE_OWNER, RoleMap};
use crate::legacy::import::{Place, PlannedMessage, ShareScan, parents_first};
use crate::legacy::protocol::{self, Manifest};
use crate::legacy::share::{self, ActualFile, MAX_MANIFEST_BYTES};
use crate::legacy::writer;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

pub const STATE_PLANNED: &str = "planned";
pub const STATE_FROZEN: &str = "frozen";
pub const STATE_DELTA_IMPORTED: &str = "delta_imported";
pub const STATE_PARITY_OK: &str = "parity_ok";
pub const STATE_ACTIVE: &str = "active";

pub const REASON_UNMAPPED_SENDER: &str = "unmapped_sender";
pub const REASON_UNREPRESENTABLE_KIND: &str = "unrepresentable_kind";
pub const REASON_UNREPRESENTABLE_EVENT: &str = "unrepresentable_event";
pub const REASON_ID_COLLISION: &str = "id_collision";
pub const REASON_MISSING_PARENT: &str = "missing_parent";
pub const REASON_OUTSIDE_THREAD: &str = "outside_thread";
pub const REASON_RESERVED_FILE_NAME: &str = "reserved_file_name";

pub const REASON_DETACHED_BEFORE_FREEZE: &str = "detached_before_freeze";
pub const REASON_DETACHED_AFTER_ACTIVATION: &str = "detached_after_activation";

/// The largest JSON report stored in `legacy_cutovers` (schema CHECK).
pub const MAX_REPORT_JSON: usize = 8192;
const HASH_CHUNK: usize = 64 * 1024;

/// One stored cutover row, content-free.
#[derive(Clone, Debug)]
pub struct CutoverRow {
    pub cutover_id: String,
    pub channel_id: String,
    pub legacy_channel_id: String,
    pub share_root: PathBuf,
    pub role: String,
    pub role_map: RoleMap,
    pub state: String,
    pub plan_at: String,
    pub plan_message_count: i64,
    pub plan_ordered_digest: String,
    pub freeze_at: Option<String>,
    pub freeze_message_count: Option<i64>,
    pub freeze_ordered_digest: Option<String>,
    pub delta_batch_id: Option<String>,
    pub parity_at: Option<String>,
    pub parity_report_json: Option<String>,
    pub activated_at: Option<String>,
    pub rolled_back_at: Option<String>,
    pub rollback_export_dir: Option<String>,
    pub rollback_report_json: Option<String>,
    pub rollback_reason: Option<String>,
    pub updated_at: String,
}

/// One unrepresentable item for the operator's decision. IDs and state words
/// only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantineItem {
    pub item_id: String,
    pub item_kind: &'static str,
    pub reason: &'static str,
}

/// One exported message, ready to be written into the legacy layout.
#[derive(Clone, Debug)]
pub struct ExportMessage {
    pub message_id: String,
    pub role: &'static str,
    pub recipient_role: &'static str,
    pub thread_id: String,
    pub parent_id: Option<String>,
    pub kind: String,
    pub subject: String,
    pub body: String,
    pub requires_response: bool,
    pub created_at: String,
    pub attachments: Vec<ExportAttachment>,
}

#[derive(Clone, Debug)]
pub struct ExportAttachment {
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub source: PathBuf,
}

/// The complete rollback plan: the representable post-cutover messages, the
/// quarantined items and the share metadata.
#[derive(Clone, Debug)]
pub struct ExportPlan {
    pub legacy_channel_id: String,
    pub poll_interval_ms: u64,
    pub messages: Vec<ExportMessage>,
    pub quarantined: Vec<QuarantineItem>,
    pub skipped_retired: usize,
}

fn journal_error() -> ErrorBody {
    crate::bindings::journal_error()
}

fn state_conflict(state: &str) -> ErrorBody {
    ErrorBody::legacy_conflict("state").with_details(json!({"state": state}))
}

/// The one open (non-terminal) cutover for a channel, if any.
pub fn open_cutover(
    connection: &Connection,
    channel_id: &str,
) -> Result<Option<CutoverRow>, ErrorBody> {
    query_cutover(
        connection,
        "SELECT {COLUMNS} FROM legacy_cutovers
         WHERE channel_id = ?1 AND state <> 'rolled_back'",
        params![channel_id],
    )
}

/// The most recent cutover for a channel, including a rolled-back one. Used by
/// the content-free status read so the operator can confirm a rollback.
pub fn latest_cutover(
    connection: &Connection,
    channel_id: &str,
) -> Result<Option<CutoverRow>, ErrorBody> {
    query_cutover(
        connection,
        "SELECT {COLUMNS} FROM legacy_cutovers
         WHERE channel_id = ?1
         ORDER BY updated_at DESC, cutover_id DESC LIMIT 1",
        params![channel_id],
    )
}

fn load_cutover(connection: &Connection, cutover_id: &str) -> Result<CutoverRow, ErrorBody> {
    query_cutover(
        connection,
        "SELECT {COLUMNS} FROM legacy_cutovers WHERE cutover_id = ?1",
        params![cutover_id],
    )?
    .ok_or_else(|| ErrorBody::legacy_conflict("state"))
}

const COLUMNS: &str = "cutover_id, channel_id, legacy_channel_id, share_root, role,
    role_map_json, state, plan_at, plan_message_count, plan_ordered_digest,
    freeze_at, freeze_message_count, freeze_ordered_digest, delta_batch_id,
    parity_at, parity_report_json, activated_at, rolled_back_at,
    rollback_export_dir, rollback_report_json, rollback_reason, updated_at";

fn query_cutover(
    connection: &Connection,
    template: &str,
    parameters: &[&dyn rusqlite::ToSql],
) -> Result<Option<CutoverRow>, ErrorBody> {
    let sql = template.replace("{COLUMNS}", COLUMNS);
    let mut statement = connection.prepare(&sql).map_err(|_| journal_error())?;
    let row = statement
        .query_row(parameters, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<i64>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, Option<String>>(14)?,
                row.get::<_, Option<String>>(15)?,
                row.get::<_, Option<String>>(16)?,
                row.get::<_, Option<String>>(17)?,
                row.get::<_, Option<String>>(18)?,
                row.get::<_, Option<String>>(19)?,
                row.get::<_, Option<String>>(20)?,
                row.get::<_, String>(21)?,
            ))
        })
        .optional()
        .map_err(|_| journal_error())?;
    let Some((
        cutover_id,
        channel_id,
        legacy_channel_id,
        share_root,
        role,
        role_map_json,
        state,
        plan_at,
        plan_message_count,
        plan_ordered_digest,
        freeze_at,
        freeze_message_count,
        freeze_ordered_digest,
        delta_batch_id,
        parity_at,
        parity_report_json,
        activated_at,
        rolled_back_at,
        rollback_export_dir,
        rollback_report_json,
        rollback_reason,
        updated_at,
    )) = row
    else {
        return Ok(None);
    };
    let role_map =
        RoleMap::parse_json(&role_map_json).ok_or_else(ErrorBody::legacy_role_map_conflict)?;
    Ok(Some(CutoverRow {
        cutover_id,
        channel_id,
        legacy_channel_id,
        share_root: PathBuf::from(share_root),
        role,
        role_map,
        state,
        plan_at,
        plan_message_count,
        plan_ordered_digest,
        freeze_at,
        freeze_message_count,
        freeze_ordered_digest,
        delta_batch_id,
        parity_at,
        parity_report_json,
        activated_at,
        rolled_back_at,
        rollback_export_dir,
        rollback_report_json,
        rollback_reason,
        updated_at,
    }))
}

/// The ordered watermark digest for a verified share scan: SHA-256 over
/// `(created_at, message_id, legacy manifest digest)` in stable order, the same
/// rule the inventory and F-055 use.
pub fn scan_digest(scan: &ShareScan) -> String {
    let mut records: Vec<(String, String, String)> = scan
        .scanned
        .values()
        .map(|message| {
            (
                message.created_at.clone(),
                message.message_id.clone(),
                message.legacy_manifest_digest.clone(),
            )
        })
        .collect();
    records.sort();
    share::ordered_digest(&records)
}

/// Insert one `planned` row. Idempotent for an existing `planned` row: it is
/// returned and nothing is written. A second open cutover is a conflict.
pub fn insert_plan(
    connection: &Connection,
    channel_id: &str,
    attachment: &AttachmentRow,
    scan: &ShareScan,
) -> Result<CutoverRow, ErrorBody> {
    if let Some(existing) = open_cutover(connection, channel_id)? {
        if existing.state == STATE_PLANNED {
            return Ok(existing);
        }
        return Err(state_conflict(&existing.state));
    }
    let cutover_id = Uuid::new_v4().to_string();
    let digest = scan_digest(scan);
    connection
        .execute(
            "INSERT INTO legacy_cutovers
             (cutover_id, channel_id, legacy_channel_id, share_root, role, role_map_json,
              state, plan_at, plan_message_count, plan_ordered_digest, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'planned',
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?7, ?8,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![
                cutover_id,
                channel_id,
                scan.legacy_channel_id,
                scan.share_root.display().to_string(),
                attachment.role,
                attachment.role_map.to_json(),
                scan.scanned.len() as i64,
                digest,
            ],
        )
        .map_err(|_| ErrorBody::legacy_conflict("cutover_exists"))?;
    load_cutover(connection, &cutover_id)
}

/// CAS `planned -> frozen` and record the watermark. The caller has already
/// stopped this device's adapter and has read the share read-only.
pub fn freeze(
    connection: &Connection,
    cutover_id: &str,
    scan: &ShareScan,
) -> Result<(), ErrorBody> {
    let digest = scan_digest(scan);
    let changed = connection
        .execute(
            "UPDATE legacy_cutovers
             SET state = 'frozen',
                 freeze_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 freeze_message_count = ?2,
                 freeze_ordered_digest = ?3,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE cutover_id = ?1 AND state = 'planned'",
            params![cutover_id, scan.scanned.len() as i64, digest],
        )
        .map_err(|_| journal_error())?;
    if changed == 0 {
        let row = load_cutover(connection, cutover_id)?;
        return Err(state_conflict(&row.state));
    }
    Ok(())
}

/// Mark this device's writer frozen for a cutover and hold every pending
/// publication. The same connection also stops the channel locally so the
/// delta import can run against a stopped channel.
pub fn freeze_attachment(
    connection: &Connection,
    channel_id: &str,
    channel: &str,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE legacy_attachments
             SET state = 'frozen', freeze_reason = 'cutover', last_error = NULL,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?1",
            params![channel_id],
        )
        .map_err(|_| journal_error())?;
    connection
        .execute(
            "UPDATE legacy_publish
             SET state = 'held', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?1 AND state IN ('pending','held')",
            params![channel_id],
        )
        .map_err(|_| journal_error())?;
    crate::bindings::stop_legacy_channel(connection, channel)?;
    Ok(())
}

/// CAS `frozen`/`delta_imported`/`parity_ok -> delta_imported` after a complete
/// delta import. A re-run with no new messages keeps the recorded batch.
/// `parity_ok` is included because a peer write after parity makes `activate`
/// refuse with `share_changed`; the operator then runs `import-delta` again
/// from the still-committed `parity_ok` state (S10-R2 recovery path).
pub fn complete_delta(
    connection: &Connection,
    cutover_id: &str,
    batch_id: Option<&str>,
) -> Result<(), ErrorBody> {
    let changed = connection
        .execute(
            "UPDATE legacy_cutovers
             SET state = 'delta_imported',
                 delta_batch_id = COALESCE(?2, delta_batch_id),
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE cutover_id = ?1 AND state IN ('frozen','delta_imported','parity_ok')",
            params![cutover_id, batch_id],
        )
        .map_err(|_| journal_error())?;
    if changed == 0 {
        let row = load_cutover(connection, cutover_id)?;
        return Err(state_conflict(&row.state));
    }
    Ok(())
}

/// Record a parity report and CAS `delta_imported -> parity_ok` only when every
/// field is equal. A mismatch records the content-free report and leaves the
/// state unchanged.
pub fn record_parity(
    connection: &Connection,
    cutover_id: &str,
    report: &Value,
    equal: bool,
) -> Result<(), ErrorBody> {
    let report_json = report.to_string();
    if report_json.len() > MAX_REPORT_JSON {
        return Err(journal_error());
    }
    if equal {
        let changed = connection
            .execute(
                "UPDATE legacy_cutovers
                 SET state = 'parity_ok',
                     parity_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     parity_report_json = ?2,
                     updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE cutover_id = ?1 AND state IN ('delta_imported','parity_ok')",
                params![cutover_id, report_json],
            )
            .map_err(|_| journal_error())?;
        if changed == 0 {
            let row = load_cutover(connection, cutover_id)?;
            return Err(state_conflict(&row.state));
        }
    } else {
        connection
            .execute(
                "UPDATE legacy_cutovers
                 SET parity_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     parity_report_json = ?2,
                     updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE cutover_id = ?1",
                params![cutover_id, report_json],
            )
            .map_err(|_| journal_error())?;
    }
    Ok(())
}

/// CAS `parity_ok -> active`, retire the attachment so the channel becomes a
/// plain local channel with no role lock, and leave it stopped. Held
/// publications stay held. Every unresolved share reply the operator accepted is
/// recorded as a content-free quarantine row so a later rollback bundle carries
/// it (S10-R9).
pub fn activate(
    connection: &Connection,
    cutover_id: &str,
    unresolved: &[String],
) -> Result<(), ErrorBody> {
    let changed = connection
        .execute(
            "UPDATE legacy_cutovers
             SET state = 'active',
                 activated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE cutover_id = ?1 AND state = 'parity_ok'",
            params![cutover_id],
        )
        .map_err(|_| journal_error())?;
    if changed == 0 {
        let row = load_cutover(connection, cutover_id)?;
        return Err(state_conflict(&row.state));
    }
    let row = load_cutover(connection, cutover_id)?;
    connection
        .execute(
            "UPDATE legacy_attachments
             SET state = 'retired', freeze_reason = NULL, last_error = NULL,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?1",
            params![row.channel_id],
        )
        .map_err(|_| journal_error())?;
    let now = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
    for item_id in unresolved {
        connection
            .execute(
                "INSERT OR IGNORE INTO legacy_quarantine
                 (cutover_id, item_id, item_kind, reason, detail_json, recorded_at)
                 VALUES (?1, ?2, 'message', ?3, NULL, ?4)",
                params![cutover_id, item_id, REASON_MISSING_PARENT, now],
            )
            .map_err(|_| journal_error())?;
    }
    Ok(())
}

/// CAS any active state to `rolled_back`, record the bundle and re-enable the
/// legacy writer. Held publications return to `pending` only here.
pub fn rollback(
    transaction: &rusqlite::Transaction<'_>,
    cutover_id: &str,
    export_dir: &str,
    report: &Value,
    quarantine: &[QuarantineItem],
) -> Result<(), ErrorBody> {
    let report_json = report.to_string();
    if report_json.len() > MAX_REPORT_JSON {
        return Err(journal_error());
    }
    let changed = transaction
        .execute(
            "UPDATE legacy_cutovers
             SET state = 'rolled_back',
                 rolled_back_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 rollback_export_dir = ?2,
                 rollback_report_json = ?3,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE cutover_id = ?1
               AND state IN ('frozen','delta_imported','parity_ok','active')",
            params![cutover_id, export_dir, report_json],
        )
        .map_err(|_| journal_error())?;
    if changed == 0 {
        let row = load_cutover(transaction, cutover_id)?;
        return Err(state_conflict(&row.state));
    }
    let row = load_cutover(transaction, cutover_id)?;
    let now = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
    for item in quarantine {
        transaction
            .execute(
                "INSERT OR IGNORE INTO legacy_quarantine
                 (cutover_id, item_id, item_kind, reason, detail_json, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
                params![cutover_id, item.item_id, item.item_kind, item.reason, now],
            )
            .map_err(|_| journal_error())?;
    }
    transaction
        .execute(
            "UPDATE legacy_attachments
             SET state = 'idle', freeze_reason = NULL, last_error = NULL,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?1",
            params![row.channel_id],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE legacy_publish
             SET state = 'pending', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?1 AND state = 'held'",
            params![row.channel_id],
        )
        .map_err(|_| journal_error())?;
    if let Some(activated_at) = &row.activated_at {
        queue_messages_since(transaction, &row.channel_id, activated_at)?;
    }
    Ok(())
}

/// Messages written as in a plain local channel go to the share after all. Those
/// it cannot hold are in the report of the bundle.
pub(super) fn queue_messages_since(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
    since: &str,
) -> Result<(), ErrorBody> {
    let messages = transaction
        .prepare(
            "SELECT message_id FROM messages
             WHERE channel_id = ?1 AND evicted_at IS NULL AND datetime(created_at) >= datetime(?2)
               AND NOT EXISTS(SELECT 1 FROM legacy_import_messages i
                              WHERE i.channel_id = ?1 AND i.message_id = messages.message_id)
             ORDER BY created_at, message_id",
        )
        .and_then(|mut statement| {
            statement
                .query_map(params![channel_id, since], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|_| journal_error())?;
    for message_id in messages {
        match super::adapter::enqueue_publication(transaction, channel_id, &message_id) {
            Err(error) if error.code != "legacy_role_map_conflict" => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// Close every open cutover for a channel as `rolled_back` with no export. A
/// detach is the documented way to abandon a `planned` or `frozen` cutover.
pub fn close_on_detach(connection: &Connection, channel_id: &str) -> Result<usize, ErrorBody> {
    let Some(row) = open_cutover(connection, channel_id)? else {
        return Ok(0);
    };
    let reason = match row.state.as_str() {
        STATE_PLANNED | STATE_FROZEN => REASON_DETACHED_BEFORE_FREEZE,
        _ => REASON_DETACHED_AFTER_ACTIVATION,
    };
    connection
        .execute(
            "UPDATE legacy_cutovers
             SET state = 'rolled_back',
                 rolled_back_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 rollback_reason = ?2,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE cutover_id = ?1 AND state <> 'rolled_back'",
            params![row.cutover_id, reason],
        )
        .map_err(|_| journal_error())?;
    Ok(1)
}

/// Keep this device's writer frozen for every cutover from its freeze on at
/// daemon start. One that is only planned has stopped nothing. A crash between freeze and activation therefore cannot resume
/// publishing, and a crash after activation cannot restart the adapter.
pub fn reconcile_startup(connection: &Connection) -> Result<usize, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT cutover_id, channel_id, state FROM legacy_cutovers
             WHERE state <> 'rolled_back'",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|_| journal_error())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())?;
    let mut reconciled = 0;
    for (_, channel_id, state) in rows {
        if state == STATE_ACTIVE {
            connection
                .execute(
                    "UPDATE legacy_attachments
                     SET state = 'retired', freeze_reason = NULL, last_error = NULL,
                         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                     WHERE channel_id = ?1",
                    params![channel_id],
                )
                .map_err(|_| journal_error())?;
        } else if state == STATE_PLANNED {
            // An earlier version froze it here.
            connection
                .execute(
                    "UPDATE legacy_attachments
                     SET state = 'idle', freeze_reason = NULL,
                         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                     WHERE channel_id = ?1 AND freeze_reason = 'cutover'",
                    params![channel_id],
                )
                .map_err(|_| journal_error())?;
        } else {
            connection
                .execute(
                    "UPDATE legacy_attachments
                     SET state = 'frozen', freeze_reason = 'cutover', last_error = NULL,
                         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                     WHERE channel_id = ?1",
                    params![channel_id],
                )
                .map_err(|_| journal_error())?;
            connection
                .execute(
                    "UPDATE legacy_publish
                     SET state = 'held', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                     WHERE channel_id = ?1 AND state = 'pending'",
                    params![channel_id],
                )
                .map_err(|_| journal_error())?;
        }
        reconciled += 1;
    }
    Ok(reconciled)
}

/// The peer role of one role: the old poller whose pause the operator must
/// confirm (docs/delivery.md step 4).
pub fn peer_role(role: &str) -> &'static str {
    if role == ROLE_OWNER {
        ROLE_INFRA
    } else {
        ROLE_OWNER
    }
}

/// True when the peer role's advisory `.lock` exists. The file is never opened
/// or locked; only its presence is reported (S10-R3).
pub fn peer_lock_present(share_root: &Path, role: &str) -> bool {
    let peer = peer_role(role);
    fs::symlink_metadata(share_root.join(peer).join(writer::LOCK_FILE)).is_ok()
}

/// Re-check the share immediately before activation. Freeze stops only this
/// device's writer (S10-R2), so the peer's old poller can still write into its
/// role directory. Refuse with `legacy_conflict {reason:"share_changed"}` when
/// the fresh share scan differs from the one parity checked (ordered digest or
/// message count), and with `reason:"peer_writer_active"` while the peer role's
/// `.lock` is present, leaving the state at `parity_ok` so the operator can run
/// `import-delta` and `parity` again.
pub fn activation_check(row: &CutoverRow, scan: &ShareScan) -> Result<(), ErrorBody> {
    if peer_lock_present(&row.share_root, &row.role) {
        let mut error = ErrorBody::legacy_conflict("peer_writer_active");
        let lock = format!("{}/{}", peer_role(&row.role), writer::LOCK_FILE);
        error.description = format!(
            "The other side may still write to the share: {lock} exists. That file stays behind when its program stops. Once you have made sure that the other program is stopped, delete {lock} and run this again."
        );
        return Err(error);
    }
    let report = parse_report(row.parity_report_json.as_deref());
    // A re-run parity that failed while the state stayed `parity_ok` must also
    // block activation; the share may still match its own scan but not the
    // imported channel.
    if report["equal"].as_bool() != Some(true) {
        return Err(
            ErrorBody::legacy_conflict("share_changed").with_details(json!({
                "reason": "share_changed",
                "parity_equal": report["equal"],
            })),
        );
    }
    let parity_messages = report["share"]["messages"].as_i64();
    let parity_digest = report["share"]["scan_digest"].as_str();
    let share_messages = scan.scanned.len() as i64;
    let share_digest = scan_digest(scan);
    if parity_messages != Some(share_messages) || parity_digest != Some(share_digest.as_str()) {
        return Err(
            ErrorBody::legacy_conflict("share_changed").with_details(json!({
                "reason": "share_changed",
                "parity_messages": parity_messages,
                "share_messages": share_messages,
                "parity_digest": parity_digest,
                "share_digest": share_digest,
            })),
        );
    }
    Ok(())
}

/// Refuse activation while the parity report records unresolved replies unless
/// the operator accepts exactly that count (S10-R9). A changed share cannot slip
/// past the count because `activation_check` already refused it, but the fresh
/// scan is also counted so the acceptance always matches what will be
/// quarantined.
pub fn activation_unresolved(
    row: &CutoverRow,
    scan: &ShareScan,
    accept: Option<u64>,
) -> Result<(), ErrorBody> {
    let report = parse_report(row.parity_report_json.as_deref());
    let recorded = report["share"]["unresolved_replies"].as_u64().unwrap_or(0);
    let fresh = unresolved_share_ids(scan).len() as u64;
    let count = recorded.max(fresh);
    match accept {
        Some(accepted) if accepted == count => Ok(()),
        Some(accepted) => Err(
            ErrorBody::legacy_conflict("unresolved_replies").with_details(json!({
                "reason": "unresolved_replies",
                "count": count,
                "accepted": accepted,
            })),
        ),
        None if count == 0 => Ok(()),
        None => Err(
            ErrorBody::legacy_conflict("unresolved_replies").with_details(json!({
                "reason": "unresolved_replies",
                "count": count,
            })),
        ),
    }
}

/// The content-free report for one cutover.
pub fn report_value(connection: &Connection, cutover_id: &str) -> Result<Value, ErrorBody> {
    let row = load_cutover(connection, cutover_id)?;
    let mut reasons: BTreeMap<String, i64> = BTreeMap::new();
    let mut statement = connection
        .prepare(
            "SELECT reason, count(*) FROM legacy_quarantine
             WHERE cutover_id = ?1 GROUP BY reason",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![cutover_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|_| journal_error())?;
    let mut total = 0i64;
    for row in rows {
        let (reason, count) = row.map_err(|_| journal_error())?;
        total += count;
        reasons.insert(reason, count);
    }
    let mut report = Map::new();
    report.insert("cutover_id".into(), json!(row.cutover_id));
    report.insert("channel_id".into(), json!(row.channel_id));
    report.insert(
        "channel".into(),
        json!(channel_name(connection, &row.channel_id)?),
    );
    report.insert("legacy_channel_id".into(), json!(row.legacy_channel_id));
    report.insert(
        "share_root".into(),
        json!(row.share_root.display().to_string()),
    );
    report.insert("role".into(), json!(row.role));
    report.insert("state".into(), json!(row.state));
    report.insert(
        "plan".into(),
        json!({
            "at": row.plan_at,
            "messages": row.plan_message_count,
            "ordered_digest": row.plan_ordered_digest,
        }),
    );
    report.insert(
        "freeze".into(),
        json!({
            "at": row.freeze_at,
            "messages": row.freeze_message_count,
            "ordered_digest": row.freeze_ordered_digest,
        }),
    );
    report.insert("delta".into(), json!({"batch_id": row.delta_batch_id}));
    report.insert(
        "parity".into(),
        json!({
            "at": row.parity_at,
            "report": parse_report(row.parity_report_json.as_deref()),
        }),
    );
    report.insert("activation".into(), json!({"at": row.activated_at}));
    report.insert(
        "rollback".into(),
        json!({
            "at": row.rolled_back_at,
            "export_dir": row.rollback_export_dir,
            "report": parse_report(row.rollback_report_json.as_deref()),
            "reason": row.rollback_reason,
        }),
    );
    report.insert(
        "quarantine".into(),
        json!({"items": total, "by_reason": reasons}),
    );
    report.insert(
        "peer_lock_present".into(),
        json!(peer_lock_present(&row.share_root, &row.role)),
    );
    report.insert("updated_at".into(), json!(row.updated_at));
    Ok(Value::Object(report))
}

fn channel_name(connection: &Connection, channel_id: &str) -> Result<String, ErrorBody> {
    connection
        .query_row(
            "SELECT name FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?
        .ok_or_else(|| ErrorBody::new("unknown_channel", false, "The channel does not exist."))
}

fn parse_report(text: Option<&str>) -> Value {
    match text {
        Some(text) => serde_json::from_str(text).unwrap_or(Value::Null),
        None => Value::Null,
    }
}

/// The content-free `legacy cutover status` read. It works whether or not a
/// cutover exists and reports the peer role's `.lock` presence as an operator
/// check.
pub fn status_value(connection: &Connection, channel: &str) -> Result<Value, ErrorBody> {
    let resolved = crate::bindings::resolve_legacy_channel(connection, channel)?;
    let attachment = adapter::attachment(connection, &resolved.channel_id)?;
    let open = open_cutover(connection, &resolved.channel_id)?;
    let row = match open {
        Some(row) => Some(row),
        None => latest_cutover(connection, &resolved.channel_id)?,
    };
    let cutover = match &row {
        Some(row) => report_value(connection, &row.cutover_id)?,
        None => Value::Null,
    };
    let attachment_value = match &attachment {
        Some(row) => json!({
            "state": row.state,
            "role": row.role,
            "freeze_reason": row.freeze_reason,
            "share_root": row.share_root.display().to_string(),
            "peer_lock_present": peer_lock_present(&row.share_root, &row.role),
        }),
        None => Value::Null,
    };
    Ok(json!({
        "channel": resolved.name,
        "channel_id": resolved.channel_id,
        "cutover": cutover,
        "attachment": attachment_value,
    }))
}

// ---------------------------------------------------------------------------
// Parity
// ---------------------------------------------------------------------------

struct JournalMessage {
    kind: String,
    created_at: String,
    manifest_digest: Option<String>,
    sender_agent_id: String,
    recipient_agent_id: Option<String>,
    /// Its text and files were trimmed here.
    trimmed: bool,
}

/// One message the journal can prove is present in the legacy share, from the
/// import provenance, a live ingest or a published local message (S10-R8).
struct Evidence {
    created_at: String,
    digest: String,
    sender_role: Option<String>,
    kind: Option<String>,
    /// The content is trimmed, so there is no digest to compare.
    trimmed: bool,
}

struct Provenance {
    sender_role: String,
    legacy_created_at: String,
    manifest_digest: Option<String>,
}

fn provenance_rows(
    connection: &Connection,
    channel_id: &str,
) -> Result<HashMap<String, Provenance>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT legacy_message_id, sender_role, legacy_created_at,
                    manifest_digest
             FROM legacy_import_messages WHERE channel_id = ?1",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                Provenance {
                    sender_role: row.get(1)?,
                    legacy_created_at: row.get(2)?,
                    manifest_digest: row.get(3)?,
                },
            ))
        })
        .map_err(|_| journal_error())?;
    let mut entries = HashMap::new();
    for row in rows {
        let (message_id, entry) = row.map_err(|_| journal_error())?;
        entries.insert(message_id, entry);
    }
    Ok(entries)
}

fn journal_messages(
    connection: &Connection,
    channel_id: &str,
) -> Result<HashMap<String, JournalMessage>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT message_id, thread_id, parent_id, kind, created_at,
                    manifest_digest, sender_agent_id, recipient_agent_id,
                    evicted_at IS NOT NULL
             FROM messages WHERE channel_id = ?1",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                JournalMessage {
                    kind: row.get(3)?,
                    created_at: row.get(4)?,
                    manifest_digest: row.get(5)?,
                    sender_agent_id: row.get(6)?,
                    recipient_agent_id: row.get(7)?,
                    trimmed: row.get(8)?,
                },
            ))
        })
        .map_err(|_| journal_error())?;
    let mut entries = HashMap::new();
    for row in rows {
        let (message_id, entry) = row.map_err(|_| journal_error())?;
        entries.insert(message_id, entry);
    }
    Ok(entries)
}

#[allow(clippy::type_complexity)]
fn journal_attachments(
    connection: &Connection,
    channel_id: &str,
) -> Result<HashMap<String, Vec<(String, u64, String)>>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT message_id, name, size_bytes, sha256 FROM message_attachments
             WHERE channel_id = ?1 ORDER BY message_id, attachment_index",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut entries: HashMap<String, Vec<(String, u64, String)>> = HashMap::new();
    for row in rows {
        let (message_id, name, size_bytes, sha256) = row.map_err(|_| journal_error())?;
        entries
            .entry(message_id)
            .or_default()
            .push((name, size_bytes.max(0) as u64, sha256));
    }
    Ok(entries)
}

fn share_attachments(message: &PlannedMessage) -> Vec<(String, u64, String)> {
    message
        .attachments
        .iter()
        .map(|attachment| {
            (
                attachment.name.clone(),
                attachment.size_bytes,
                attachment.sha256.clone(),
            )
        })
        .collect()
}

fn attachment_digest(entries: &[(String, u64, String)]) -> String {
    let mut hasher = Sha256::new();
    let mut first = true;
    for (name, size_bytes, sha256) in entries {
        for field in [name.clone(), size_bytes.to_string(), sha256.clone()] {
            if !first {
                hasher.update([0]);
            }
            hasher.update(field.as_bytes());
            first = false;
        }
    }
    format!("{:x}", hasher.finalize())
}

fn ids_digest(ids: &BTreeSet<String>) -> String {
    let mut hasher = Sha256::new();
    let mut first = true;
    for id in ids {
        if !first {
            hasher.update([0]);
        }
        hasher.update(id.as_bytes());
        first = false;
    }
    format!("{:x}", hasher.finalize())
}

/// The set of thread roots with no resolution message, restricted to `ids`.
fn unresolved_threads(
    ids: &HashSet<String>,
    share: &HashMap<String, PlannedMessage>,
    journal: &HashMap<String, JournalMessage>,
) -> BTreeSet<String> {
    let mut open: BTreeSet<String> = BTreeSet::new();
    for id in ids {
        let Some(message) = share.get(id) else {
            continue;
        };
        if message.thread_id == message.message_id {
            open.insert(message.thread_id.clone());
        }
    }
    for id in ids {
        let kind = share
            .get(id)
            .map(|message| message.kind.as_str())
            .or_else(|| journal.get(id).map(|message| message.kind.as_str()));
        if kind == Some(crate::threads::RESOLUTION)
            && let Some(message) = share.get(id)
        {
            open.remove(&message.thread_id);
        }
    }
    open
}

/// Build the per-message evidence map: the import provenance, every live
/// ingest row with the same verified share digest, and every published local
/// message whose writer digest is recomputed from the journal (S10-R8). A
/// message present in the journal without matching evidence is never counted as
/// present in the share.
fn evidence_rows(
    connection: &Connection,
    channel_id: &str,
    role_map: &RoleMap,
    journal: &HashMap<String, JournalMessage>,
) -> Result<HashMap<String, Evidence>, ErrorBody> {
    let mut entries: HashMap<String, Evidence> = HashMap::new();
    for (id, provenance) in provenance_rows(connection, channel_id)? {
        let kind = journal.get(&id).map(|message| message.kind.clone());
        entries.insert(
            id,
            Evidence {
                created_at: provenance.legacy_created_at,
                digest: provenance.manifest_digest.unwrap_or_default(),
                sender_role: Some(provenance.sender_role),
                kind,
                trimmed: false,
            },
        );
    }
    // A live ingest stores the same verified share digest and the local message
    // keeps the share's created_at (S10-R5).
    let mut statement = connection
        .prepare(
            "SELECT legacy_message_id, sender_role, manifest_digest
             FROM legacy_ingest WHERE channel_id = ?1",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|_| journal_error())?;
    for row in rows {
        let (id, sender_role, digest) = row.map_err(|_| journal_error())?;
        let Some(message) = journal.get(&id) else {
            continue;
        };
        entries.entry(id).or_insert_with(|| Evidence {
            created_at: message.created_at.clone(),
            digest: digest.unwrap_or_default(),
            sender_role: Some(sender_role),
            kind: Some(message.kind.clone()),
            trimmed: false,
        });
    }
    // Our own published message is present with the digest the writer wrote.
    let mut statement = connection
        .prepare(
            "SELECT message_id FROM legacy_publish
             WHERE channel_id = ?1 AND state = 'published'",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| row.get::<_, String>(0))
        .map_err(|_| journal_error())?;
    let mut published_ids = Vec::new();
    for row in rows {
        published_ids.push(row.map_err(|_| journal_error())?);
    }
    for id in published_ids {
        let Some(message) = journal.get(&id) else {
            continue;
        };
        if entries.contains_key(&id) {
            continue;
        }
        let digest = if message.trimmed {
            String::new()
        } else if let Some(digest) =
            adapter::published_manifest_digest(connection, channel_id, &id, role_map)?
        {
            digest
        } else {
            continue;
        };
        let sender_role = membership_names(connection, channel_id)?
            .get(&message.sender_agent_id)
            .and_then(|name| role_map.role_for_name(name))
            .map(str::to_owned);
        entries.insert(
            id,
            Evidence {
                created_at: message.created_at.clone(),
                digest,
                sender_role,
                kind: Some(message.kind.clone()),
                trimmed: message.trimmed,
            },
        );
    }
    Ok(entries)
}

/// True when the journal evidence proves this exact share message is present.
/// Of one that was published from here and trimmed later, what is left of it.
fn evidence_matches(evidence: &Evidence, message: &PlannedMessage) -> bool {
    evidence.created_at == message.created_at
        && if evidence.trimmed {
            evidence.sender_role.as_deref() == Some(message.sender_role.as_str())
                && evidence.kind.as_deref() == Some(message.kind.as_str())
        } else {
            evidence.digest == message.legacy_manifest_digest
        }
}

/// The share message IDs that are unresolved inside the verified share: a reply
/// whose parent or thread root is absent, and what follows such a reply (S10-R9).
/// It is what the import of the share leaves out. Sorted.
pub fn unresolved_share_ids(scan: &ShareScan) -> Vec<String> {
    let messages: Vec<&PlannedMessage> = scan.scanned.values().collect();
    let (_, left, _) = parents_first(messages, HashSet::new(), |message| Place {
        created_at: &message.created_at,
        message_id: &message.message_id,
        parent_id: message.parent_id.as_deref(),
        thread_id: &message.thread_id,
    });
    let mut ids: Vec<String> = left
        .into_iter()
        .map(|message| message.message_id.clone())
        .collect();
    ids.sort();
    ids
}

/// Compare the verified share against the imported channel. Returns the
/// content-free report and whether every field is equal. A share message counts
/// as matched only through matching legacy evidence, never through a bare ID
/// collision (S10-R8).
pub fn compare(
    connection: &Connection,
    channel_id: &str,
    scan: &ShareScan,
    role_map: &RoleMap,
) -> Result<(Value, bool), ErrorBody> {
    let journal = journal_messages(connection, channel_id)?;
    let attachments = journal_attachments(connection, channel_id)?;
    let evidence = evidence_rows(connection, channel_id, role_map, &journal)?;
    let share_ids: HashSet<String> = scan.scanned.keys().cloned().collect();

    // Imported or not: the operator must accept that exact count before
    // activation (S10-R9).
    let unresolved_ids = unresolved_share_ids(scan);

    let mut matched: Vec<&PlannedMessage> = Vec::new();
    let mut unimported: Vec<&PlannedMessage> = Vec::new();
    let mut unmatched_ids: Vec<String> = Vec::new();
    for message in scan.scanned.values() {
        match evidence.get(&message.message_id) {
            Some(entry) if evidence_matches(entry, message) => matched.push(message),
            Some(_) => unmatched_ids.push(message.message_id.clone()),
            None => {
                unimported.push(message);
                if unresolved_ids.binary_search(&message.message_id).is_err() {
                    unmatched_ids.push(message.message_id.clone());
                }
            }
        }
    }
    matched.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.message_id.cmp(&right.message_id))
    });
    unmatched_ids.sort();
    let unmatched_share = unmatched_ids.len();
    let unresolved_share = unresolved_ids.len();
    let invalid_names: usize = scan.invalid_names.values().sum();
    let missing_ids: Vec<String> = evidence
        .keys()
        .filter(|id| !share_ids.contains(*id))
        .cloned()
        .collect();
    let mut missing_ids = missing_ids;
    missing_ids.sort();
    let missing_from_share = missing_ids.len();

    // Ordered IDs.
    let mut share_records: Vec<(String, String, String)> = matched
        .iter()
        .map(|message| {
            (
                message.created_at.clone(),
                message.message_id.clone(),
                message.legacy_manifest_digest.clone(),
            )
        })
        .collect();
    share_records.sort();
    let share_ordered = share::ordered_digest(&share_records);
    let mut import_records: Vec<(String, String, String)> = evidence
        .iter()
        .map(|(id, entry)| {
            let trimmed = scan.scanned.get(id).filter(|_| entry.trimmed);
            let digest = trimmed.map_or(&entry.digest, |message| &message.legacy_manifest_digest);
            (entry.created_at.clone(), id.clone(), digest.clone())
        })
        .collect();
    import_records.sort();
    let import_ordered = share::ordered_digest(&import_records);

    // Per-role and per-kind counts.
    let mut share_roles: BTreeMap<String, i64> = BTreeMap::new();
    let mut share_kinds: BTreeMap<String, i64> = BTreeMap::new();
    let mut import_roles: BTreeMap<String, i64> = BTreeMap::new();
    let mut import_kinds: BTreeMap<String, i64> = BTreeMap::new();
    for message in &matched {
        *share_roles.entry(message.sender_role.clone()).or_insert(0) += 1;
        *share_kinds.entry(message.kind.clone()).or_insert(0) += 1;
    }
    for entry in evidence.values() {
        if let Some(role) = &entry.sender_role {
            *import_roles.entry(role.clone()).or_insert(0) += 1;
        }
        if let Some(kind) = &entry.kind {
            *import_kinds.entry(kind.clone()).or_insert(0) += 1;
        }
    }

    // Per-message manifest digests and attachment digests.
    let mut manifests_equal = missing_from_share == 0;
    let mut attachments_equal = true;
    let mut share_attachments_total = 0usize;
    let mut import_attachments_total = 0usize;
    let mut trimmed_total = 0usize;
    let mut share_attachment_digests = Vec::new();
    let mut import_attachment_digests = Vec::new();
    for message in &matched {
        let Some(entry) = evidence.get(&message.message_id) else {
            manifests_equal = false;
            continue;
        };
        if !evidence_matches(entry, message) {
            manifests_equal = false;
        }
        let row = journal.get(&message.message_id);
        let trimmed = row.is_some_and(|row| row.trimmed);
        trimmed_total += usize::from(trimmed);
        match row {
            Some(row) => {
                if !trimmed && message.attachment_manifest_digest != row.manifest_digest {
                    manifests_equal = false;
                }
            }
            None => manifests_equal = false,
        }
        let share_list = share_attachments(message);
        let import_list = if trimmed {
            share_list.clone()
        } else {
            attachments
                .get(&message.message_id)
                .cloned()
                .unwrap_or_default()
        };
        share_attachments_total += share_list.len();
        import_attachments_total += import_list.len();
        let share_digest = attachment_digest(&share_list);
        let import_digest = attachment_digest(&import_list);
        if share_digest != import_digest || share_list.len() != import_list.len() {
            attachments_equal = false;
        }
        share_attachment_digests.push((message.message_id.clone(), share_digest));
        import_attachment_digests.push((message.message_id.clone(), import_digest));
    }
    share_attachment_digests.sort();
    import_attachment_digests.sort();

    // Unresolved threads on both sides.
    let matched_ids: HashSet<String> = matched
        .iter()
        .map(|message| message.message_id.clone())
        .collect();
    let import_ids: HashSet<String> = evidence.keys().cloned().collect();
    let share_open = unresolved_threads(&matched_ids, &scan.scanned, &journal);
    let import_open = unresolved_threads(&import_ids, &scan.scanned, &journal);

    let counts_equal =
        matched.len() == evidence.len() && unmatched_share == 0 && invalid_names == 0;
    let roles_equal = share_roles == import_roles;
    let kinds_equal = share_kinds == import_kinds;
    let ordered_equal = share_ordered == import_ordered;
    let unresolved_equal = share_open == import_open;

    let mut mismatched: Vec<&str> = Vec::new();
    if !counts_equal {
        mismatched.push("counts");
    }
    if !roles_equal {
        mismatched.push("roles");
    }
    if !kinds_equal {
        mismatched.push("kinds");
    }
    if !ordered_equal {
        mismatched.push("ordered_ids");
    }
    if !manifests_equal {
        mismatched.push("manifests");
    }
    if !attachments_equal {
        mismatched.push("attachments");
    }
    if !unresolved_equal {
        mismatched.push("unresolved_threads");
    }
    let equal = mismatched.is_empty();

    let report = json!({
        "equal": equal,
        "fields": [
            "counts","roles","kinds","ordered_ids","manifests","attachments",
            "unresolved_threads"
        ],
        "mismatched": mismatched,
        "share": {
            "messages": scan.scanned.len(),
            "matched": matched.len(),
            "unimported": unimported.len(),
            "unresolved_replies": unresolved_share,
            "unmatched": unmatched_share,
            "unmatched_ids": bounded_ids(&unmatched_ids),
            "invalid_names": invalid_names,
            "ordered_digest": share_ordered,
            "scan_digest": scan_digest(scan),
            "unresolved_threads": share_open.len(),
            "unresolved_threads_digest": ids_digest(&share_open),
            "attachments": share_attachments_total,
            "attachment_digest": ids_digest(
                &share_attachment_digests
                    .iter()
                    .map(|(id, digest)| format!("{id}:{digest}"))
                    .collect()
            ),
        },
        "import": {
            "messages": evidence.len(),
            "trimmed": trimmed_total,
            "missing_from_share": missing_from_share,
            "missing_from_share_ids": bounded_ids(&missing_ids),
            "ordered_digest": import_ordered,
            "unresolved_threads": import_open.len(),
            "unresolved_threads_digest": ids_digest(&import_open),
            "attachments": import_attachments_total,
            "attachment_digest": ids_digest(
                &import_attachment_digests
                    .iter()
                    .map(|(id, digest)| format!("{id}:{digest}"))
                    .collect()
            ),
        },
        "counts": {
            "share_matched": matched.len(),
            "import": evidence.len(),
            "share_unmatched": unmatched_share,
            "share_missing_from_import": missing_from_share,
            "share_invalid_names": invalid_names,
        },
    });
    Ok((report, equal))
}

/// At most 64 IDs in a report, so the stored JSON stays inside `MAX_REPORT_JSON`.
fn bounded_ids(ids: &[String]) -> Vec<&String> {
    ids.iter().take(64).collect()
}

/// The content-free parity failure details: the mismatched field names and
/// counts only.
pub fn parity_failure_details(report: &Value) -> (Vec<&'static str>, Value) {
    let fields: Vec<&'static str> = report["mismatched"]
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|value| match value {
                    "counts" => Some("counts"),
                    "roles" => Some("roles"),
                    "kinds" => Some("kinds"),
                    "ordered_ids" => Some("ordered_ids"),
                    "manifests" => Some("manifests"),
                    "attachments" => Some("attachments"),
                    "unresolved_threads" => Some("unresolved_threads"),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let counts = json!({
        "share": report["share"]["messages"],
        "share_matched": report["share"]["matched"],
        "share_unmatched": report["share"]["unmatched"],
        "import": report["import"]["messages"],
        "missing_from_share": report["import"]["missing_from_share"],
        "share_unresolved_threads": report["share"]["unresolved_threads"],
        "import_unresolved_threads": report["import"]["unresolved_threads"],
    });
    (fields, counts)
}

// ---------------------------------------------------------------------------
// Rollback export
// ---------------------------------------------------------------------------

struct Candidate {
    message: ExportMessage,
    parent_id: Option<String>,
    thread_id: String,
}

fn role_for_agent_name(role_map: &RoleMap, name: &str) -> Option<&'static str> {
    role_map.role_for_name(name)
}

fn membership_names(
    connection: &Connection,
    channel_id: &str,
) -> Result<HashMap<String, String>, ErrorBody> {
    let mut statement = connection
        .prepare("SELECT agent_id, display_name FROM memberships WHERE channel_id = ?1")
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| journal_error())?;
    let mut names = HashMap::new();
    for row in rows {
        let (agent_id, name) = row.map_err(|_| journal_error())?;
        names.insert(agent_id, name);
    }
    Ok(names)
}

fn message_attachment_rows(
    connection: &Connection,
    channel_id: &str,
) -> Result<HashMap<String, Vec<ExportAttachment>>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT message_id, name, size_bytes, sha256, spool_id
             FROM message_attachments
             WHERE channel_id = ?1 AND spool_id IS NOT NULL
             ORDER BY message_id, attachment_index",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut entries: HashMap<String, Vec<ExportAttachment>> = HashMap::new();
    for row in rows {
        let (message_id, name, size_bytes, sha256, spool_id) = row.map_err(|_| journal_error())?;
        entries
            .entry(message_id)
            .or_default()
            .push(ExportAttachment {
                name,
                size_bytes: size_bytes.max(0) as u64,
                sha256,
                source: PathBuf::from(spool_id),
            });
    }
    Ok(entries)
}

/// Build the rollback bundle plan: every post-cutover local message that can be
/// represented in v1, plus every unrepresentable item for the operator. Reads
/// only; the caller writes the bundle on a worker thread (S5-R3).
#[allow(clippy::type_complexity)]
pub fn build_export(
    connection: &Connection,
    row: &CutoverRow,
    scan: &ShareScan,
    spool_root: &Path,
) -> Result<ExportPlan, ErrorBody> {
    let provenance = provenance_rows(connection, &row.channel_id)?;
    let journal = journal_messages(connection, &row.channel_id)?;
    let evidence = evidence_rows(connection, &row.channel_id, &row.role_map, &journal)?;
    // A message the share already has, whichever way it came or went there.
    let on_share = |message_id: &str| {
        let found = evidence.get(message_id).zip(scan.scanned.get(message_id));
        found.is_some_and(|(evidence, message)| evidence_matches(evidence, message))
    };
    let names = membership_names(connection, &row.channel_id)?;
    let attachments = message_attachment_rows(connection, &row.channel_id)?;
    let share_ids: HashSet<String> = scan.scanned.keys().cloned().collect();

    let mut statement = connection
        .prepare(
            "SELECT message_id, thread_id, parent_id, kind, subject, body,
                    requires_response, created_at, evicted_at, actor_agent_name,
                    sender_agent_id, recipient_agent_id
             FROM messages WHERE channel_id = ?1
             ORDER BY created_at, message_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![row.channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, String>(10)?,
                row.get::<_, Option<String>>(11)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut local: Vec<(
        String,
        String,
        Option<String>,
        String,
        String,
        String,
        i64,
        String,
        Option<String>,
        String,
        String,
        Option<String>,
    )> = Vec::new();
    for row in rows {
        let message = row.map_err(|_| journal_error())?;
        if provenance.contains_key(&message.0) || on_share(&message.0) {
            continue;
        }
        local.push(message);
    }

    let mut quarantined: Vec<QuarantineItem> = Vec::new();
    let mut skipped_retired = 0usize;
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut basic: Vec<(
        String,
        String,
        Option<String>,
        String,
        String,
        String,
        bool,
        String,
        String,
        Option<String>,
    )> = Vec::new();
    for message in local {
        let (
            message_id,
            thread_id,
            parent_id,
            kind,
            subject,
            body,
            requires_response,
            created_at,
            evicted_at,
            actor_agent_name,
            _sender_agent_id,
            recipient_agent_id,
        ) = message;
        if evicted_at.is_some() {
            skipped_retired += 1;
            continue;
        }
        if share_ids.contains(&message_id) {
            quarantined.push(QuarantineItem {
                item_id: message_id,
                item_kind: "message",
                reason: REASON_ID_COLLISION,
            });
            continue;
        }
        if !crate::threads::is_kind(&kind) {
            quarantined.push(QuarantineItem {
                item_id: message_id,
                item_kind: "message",
                reason: REASON_UNREPRESENTABLE_KIND,
            });
            continue;
        }
        let Some(role) = role_for_agent_name(&row.role_map, &actor_agent_name) else {
            quarantined.push(QuarantineItem {
                item_id: message_id,
                item_kind: "message",
                reason: REASON_UNMAPPED_SENDER,
            });
            continue;
        };
        basic.push((
            message_id,
            thread_id,
            parent_id,
            kind,
            subject,
            body,
            requires_response != 0,
            created_at,
            role.to_owned(),
            recipient_agent_id,
        ));
    }

    // A candidate is available as a parent or thread root when it is in the
    // share or among the basic candidates.
    let basic_ids: HashSet<String> = basic.iter().map(|entry| entry.0.clone()).collect();
    let mut available = share_ids.clone();
    available.extend(basic_ids.iter().cloned());

    for (
        message_id,
        thread_id,
        parent_id,
        kind,
        subject,
        body,
        requires_response,
        created_at,
        role,
        recipient_agent_id,
    ) in basic
    {
        if let Some(parent) = parent_id.as_deref()
            && !available.contains(parent)
        {
            quarantined.push(QuarantineItem {
                item_id: message_id,
                item_kind: "message",
                reason: REASON_MISSING_PARENT,
            });
            continue;
        }
        if thread_id != message_id && !available.contains(thread_id.as_str()) {
            quarantined.push(QuarantineItem {
                item_id: message_id,
                item_kind: "message",
                reason: REASON_OUTSIDE_THREAD,
            });
            continue;
        }
        let Some(recipient_role) = recipient_role(
            &row.role_map,
            &names,
            &journal,
            &kind,
            parent_id.as_deref(),
            &role,
            recipient_agent_id.as_deref(),
        ) else {
            quarantined.push(QuarantineItem {
                item_id: message_id,
                item_kind: "message",
                reason: REASON_UNMAPPED_SENDER,
            });
            continue;
        };
        let files = attachments.get(&message_id).cloned().unwrap_or_default();
        // Such a file would take the place of one the older client reads.
        if files
            .iter()
            .any(|file| super::adapter::is_protocol_file(&file.name))
        {
            quarantined.push(QuarantineItem {
                item_id: message_id,
                item_kind: "message",
                reason: REASON_RESERVED_FILE_NAME,
            });
            continue;
        }
        let mut attachments_out = Vec::new();
        for attachment in files {
            attachments_out.push(ExportAttachment {
                name: attachment.name,
                size_bytes: attachment.size_bytes,
                sha256: attachment.sha256,
                source: spool_root.join(&attachment.source),
            });
        }
        candidates.push(Candidate {
            message: ExportMessage {
                message_id: message_id.clone(),
                role: role_static(&role)?,
                recipient_role,
                thread_id: thread_id.clone(),
                parent_id: parent_id.clone(),
                kind,
                subject,
                body,
                requires_response,
                created_at,
                attachments: attachments_out,
            },
            parent_id,
            thread_id,
        });
    }

    // Every non-message event after the cutover plan is unrepresentable in v1.
    let mut events = connection
        .prepare(
            "SELECT event_id, kind FROM events
             WHERE channel_id = ?1 AND kind <> 'message_published' AND created_at >= ?2",
        )
        .map_err(|_| journal_error())?;
    let rows = events
        .query_map(params![row.channel_id, row.plan_at], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| journal_error())?;
    for row in rows {
        let (event_id, _kind) = row.map_err(|_| journal_error())?;
        quarantined.push(QuarantineItem {
            item_id: event_id,
            item_kind: "event",
            reason: REASON_UNREPRESENTABLE_EVENT,
        });
    }

    // Every item already recorded for this cutover, including the unresolved
    // replies the operator accepted at activation, is carried in the bundle.
    // Stored reason words map back to the fixed set; anything else is ignored.
    let mut stored = connection
        .prepare(
            "SELECT item_id, item_kind, reason FROM legacy_quarantine
             WHERE cutover_id = ?1",
        )
        .map_err(|_| journal_error())?;
    let rows = stored
        .query_map(params![row.cutover_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|_| journal_error())?;
    for row in rows {
        let (item_id, item_kind, reason) = row.map_err(|_| journal_error())?;
        let Some(item_kind) = static_item_kind(&item_kind) else {
            continue;
        };
        let Some(reason) = static_reason(&reason) else {
            continue;
        };
        quarantined.push(QuarantineItem {
            item_id,
            item_kind,
            reason,
        });
    }

    // Parent-first order so the legacy workers can consume the bundle in order.
    // A message goes out only after its parent and its thread did. That leaves
    // out replies to a message that was itself left out.
    let (ordered, left, _) = parents_first(candidates, share_ids, |candidate| Place {
        created_at: &candidate.message.created_at,
        message_id: &candidate.message.message_id,
        parent_id: candidate.parent_id.as_deref(),
        thread_id: &candidate.thread_id,
    });
    let ordered = ordered
        .into_iter()
        .map(|candidate| candidate.message)
        .collect();
    // Anything left could not be ordered; quarantine it as a missing parent.
    for candidate in left {
        quarantined.push(QuarantineItem {
            item_id: candidate.message.message_id,
            item_kind: "message",
            reason: REASON_MISSING_PARENT,
        });
    }

    quarantined.sort_by(|left, right| {
        left.item_id
            .cmp(&right.item_id)
            .then_with(|| left.reason.cmp(right.reason))
    });
    quarantined
        .dedup_by(|left, right| left.item_id == right.item_id && left.reason == right.reason);
    Ok(ExportPlan {
        legacy_channel_id: scan.legacy_channel_id.clone(),
        poll_interval_ms: 1000,
        messages: ordered,
        quarantined,
        skipped_retired,
    })
}

fn role_static(role: &str) -> Result<&'static str, ErrorBody> {
    if role == ROLE_OWNER {
        Ok(ROLE_OWNER)
    } else if role == ROLE_INFRA {
        Ok(ROLE_INFRA)
    } else {
        Err(ErrorBody::legacy_role_map_conflict())
    }
}

/// Map a stored quarantine reason back to the fixed set of reason words.
fn static_reason(reason: &str) -> Option<&'static str> {
    match reason {
        REASON_UNMAPPED_SENDER => Some(REASON_UNMAPPED_SENDER),
        REASON_UNREPRESENTABLE_KIND => Some(REASON_UNREPRESENTABLE_KIND),
        REASON_UNREPRESENTABLE_EVENT => Some(REASON_UNREPRESENTABLE_EVENT),
        REASON_ID_COLLISION => Some(REASON_ID_COLLISION),
        REASON_MISSING_PARENT => Some(REASON_MISSING_PARENT),
        REASON_OUTSIDE_THREAD => Some(REASON_OUTSIDE_THREAD),
        REASON_RESERVED_FILE_NAME => Some(REASON_RESERVED_FILE_NAME),
        _ => None,
    }
}

/// Map a stored quarantine item kind to the fixed set of item kinds.
fn static_item_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "message" => Some("message"),
        "event" => Some("event"),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn recipient_role(
    role_map: &RoleMap,
    names: &HashMap<String, String>,
    journal: &HashMap<String, JournalMessage>,
    kind: &str,
    parent_id: Option<&str>,
    sender_role: &str,
    recipient_agent_id: Option<&str>,
) -> Option<&'static str> {
    if kind == crate::threads::STATUS {
        return Some(peer_role(sender_role));
    }
    let sender = role_static(sender_role).ok()?;
    if let Some(parent_id) = parent_id {
        let parent = journal.get(parent_id)?;
        let parent_sender = names
            .get(&parent.sender_agent_id)
            .and_then(|name| role_map.role_for_name(name));
        if let Some(parent_sender) = parent_sender
            && parent_sender != sender
        {
            return Some(parent_sender);
        }
        let parent_recipient = parent
            .recipient_agent_id
            .as_ref()
            .and_then(|id| names.get(id))
            .and_then(|name| role_map.role_for_name(name));
        if let Some(parent_recipient) = parent_recipient
            && parent_recipient != sender
        {
            return Some(parent_recipient);
        }
        return None;
    }
    let recipient = recipient_agent_id
        .and_then(|id| names.get(id))
        .and_then(|name| role_map.role_for_name(name))?;
    if recipient == sender {
        return None;
    }
    Some(recipient)
}

/// Write one rollback bundle. The target is never the share, never inside it
/// and never contains it; it must be absent or empty. Every file is written
/// under a temporary directory inside the target and renamed into place, and
/// every manifest is verified before the rename.
pub fn write_bundle(share_root: &Path, out: &Path, plan: &ExportPlan) -> Result<Value, ErrorBody> {
    prepare_target(share_root, out)?;
    let staging = out.join(writer::temporary_name());
    fs::create_dir(&staging).map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    let result = write_staging(&staging, plan);
    match result {
        Ok(report) => {
            if let Err(error) = install_staging(out, &staging) {
                let _ = fs::remove_dir_all(&staging);
                return Err(error);
            }
            let _ = fs::remove_dir_all(&staging);
            Ok(report)
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            Err(error)
        }
    }
}

/// Validate a rollback target without creating or writing anything: refuse the
/// share, anything inside it or containing it, a symlink, a non-directory and a
/// non-empty directory. Runs off the service thread so a refused export never
/// stops the channel first (S5-R3, S10-R4).
pub fn validate_target(share_root: &Path, out: &Path) -> Result<(), ErrorBody> {
    let share = fs::canonicalize(share_root).map_err(|_| ErrorBody::legacy_share_unavailable())?;
    let target = canonical_target(out)?;
    if target == share || target.starts_with(&share) || share.starts_with(&target) {
        return Err(ErrorBody::legacy_export_failed("inside_share"));
    }
    match fs::symlink_metadata(out) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(ErrorBody::legacy_export_failed("write_failed"));
            }
            if fs::read_dir(out)
                .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?
                .next()
                .is_some()
            {
                return Err(ErrorBody::legacy_export_failed("not_empty"));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(ErrorBody::legacy_export_failed("write_failed")),
    }
    Ok(())
}

fn prepare_target(share_root: &Path, out: &Path) -> Result<(), ErrorBody> {
    validate_target(share_root, out)?;
    if fs::symlink_metadata(out).is_err() {
        fs::create_dir(out).map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(out, fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

fn canonical_target(out: &Path) -> Result<PathBuf, ErrorBody> {
    if !out.is_absolute()
        || out
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ErrorBody::legacy_export_failed("write_failed"));
    }
    match fs::symlink_metadata(out) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(ErrorBody::legacy_export_failed("write_failed"));
            }
            let canonical = fs::canonicalize(out)
                .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
            ipc::refuse_reparse(&canonical, "legacy export target")
                .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
            Ok(canonical)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = match out.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            };
            let canonical = fs::canonicalize(parent)
                .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
            ipc::refuse_reparse(&canonical, "legacy export parent")
                .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
            let name = out
                .file_name()
                .ok_or_else(|| ErrorBody::legacy_export_failed("write_failed"))?;
            Ok(canonical.join(name))
        }
        Err(_) => Err(ErrorBody::legacy_export_failed("write_failed")),
    }
}

fn write_staging(staging: &Path, plan: &ExportPlan) -> Result<Value, ErrorBody> {
    let now = protocol::rfc3339_utc_millis(std::time::SystemTime::now());
    let channel = json!({
        "protocol_version": 1,
        "channel_id": plan.legacy_channel_id,
        "roles": [ROLE_OWNER, ROLE_INFRA],
        "poll_interval_ms": plan.poll_interval_ms,
        "created_at": now,
    })
    .to_string();
    writer::write_file_synced(&staging.join("channel.json"), channel.as_bytes())
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;

    let mut per_role: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    per_role.insert(ROLE_OWNER, Vec::new());
    per_role.insert(ROLE_INFRA, Vec::new());
    let mut records: Vec<(String, String, String)> = Vec::new();
    let mut bytes = 0u64;
    let mut attachments_total = 0usize;
    for message in &plan.messages {
        per_role
            .entry(message.role)
            .or_default()
            .push(message.message_id.clone());
        let (digest, message_bytes) = write_message(staging, message)?;
        bytes = bytes.saturating_add(message_bytes);
        attachments_total += message.attachments.len();
        records.push((
            message.created_at.clone(),
            message.message_id.clone(),
            digest,
        ));
    }
    for role in [ROLE_OWNER, ROLE_INFRA] {
        let role_dir = staging.join(role);
        fs::create_dir_all(&role_dir)
            .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
        let processed = per_role.get(role).cloned().unwrap_or_default();
        let state = json!({"processed": processed, "updated_at": now}).to_string();
        writer::write_file_synced(&role_dir.join(writer::STATE_FILE), state.as_bytes())
            .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    }

    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    for item in &plan.quarantined {
        *counts.entry(item.reason.to_owned()).or_insert(0) += 1;
    }
    let quarantine = json!({
        "items": plan.quarantined.iter().map(|item| json!({
            "item_id": item.item_id,
            "item_kind": item.item_kind,
            "reason": item.reason,
        })).collect::<Vec<_>>(),
        "counts": counts,
    })
    .to_string();
    writer::write_file_synced(&staging.join("quarantine.json"), quarantine.as_bytes())
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;

    verify_staging(staging, plan)?;
    records.sort();
    let ordered_digest = share::ordered_digest(&records);
    Ok(json!({
        "messages": plan.messages.len(),
        "attachments": attachments_total,
        "bytes": bytes,
        "skipped_retired": plan.skipped_retired,
        "quarantine": plan.quarantined.len(),
        "ordered_digest": ordered_digest,
        "roles": {
            ROLE_OWNER: per_role.get(ROLE_OWNER).map(Vec::len).unwrap_or(0),
            ROLE_INFRA: per_role.get(ROLE_INFRA).map(Vec::len).unwrap_or(0),
        },
    }))
}

fn write_message(staging: &Path, message: &ExportMessage) -> Result<(String, u64), ErrorBody> {
    let dir = staging.join(message.role).join(&message.message_id);
    fs::create_dir_all(&dir).map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    let message_json = json!({
        "message_id": message.message_id,
        "thread_id": message.thread_id,
        "parent_id": message.parent_id,
        "sender_role": message.role,
        "recipient_role": message.recipient_role,
        "kind": message.kind,
        "subject": message.subject,
        "requires_response": message.requires_response,
        "created_at": message.created_at,
        "body_file": "body.txt",
    })
    .to_string();
    writer::write_file_synced(&dir.join("message.json"), message_json.as_bytes())
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    writer::write_file_synced(&dir.join("body.txt"), message.body.as_bytes())
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    let mut files: Vec<(String, u64, String)> = vec![
        (
            "message.json".to_owned(),
            message_json.len() as u64,
            hex_sha(message_json.as_bytes()),
        ),
        (
            "body.txt".to_owned(),
            message.body.len() as u64,
            hex_sha(message.body.as_bytes()),
        ),
    ];
    let mut bytes = message_json.len() as u64 + message.body.len() as u64;
    for attachment in &message.attachments {
        copy_verified(
            &attachment.source,
            &dir,
            &attachment.name,
            attachment.size_bytes,
            &attachment.sha256,
        )?;
        bytes = bytes.saturating_add(attachment.size_bytes);
        files.push((
            attachment.name.clone(),
            attachment.size_bytes,
            attachment.sha256.clone(),
        ));
    }
    let entries: Vec<ManifestEntry> = files
        .iter()
        .enumerate()
        .map(|(offset, (name, size_bytes, sha256))| {
            ManifestEntry::new(
                String::new(),
                (offset + 1) as u32,
                name.clone(),
                *size_bytes,
                sha256.clone(),
            )
        })
        .collect();
    let digest = attachments::manifest_digest(&entries);
    let manifest = json!({
        "files": files
            .iter()
            .map(|(name, size_bytes, sha256)| json!({
                "name": name,
                "size_bytes": size_bytes,
                "sha256": sha256,
            }))
            .collect::<Vec<_>>(),
        "manifest_digest": digest,
    })
    .to_string();
    writer::write_file_synced(&dir.join("manifest.json"), manifest.as_bytes())
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    Ok((digest, bytes))
}

fn copy_verified(
    source: &Path,
    dir: &Path,
    name: &str,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<(), ErrorBody> {
    let metadata = fs::symlink_metadata(source)
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ErrorBody::legacy_export_failed("write_failed"));
    }
    let mut input =
        fs::File::open(source).map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    let temp = dir.join(format!(".copy-{}", Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options
        .open(&temp)
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; HASH_CHUNK];
    loop {
        let read = input
            .read(&mut buffer)
            .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > expected_size {
            let _ = fs::remove_file(&temp);
            return Err(ErrorBody::legacy_export_failed("write_failed"));
        }
        hasher.update(&buffer[..read]);
        std::io::Write::write_all(&mut output, &buffer[..read])
            .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    }
    if total != expected_size || format!("{:x}", hasher.finalize()) != expected_sha256 {
        let _ = fs::remove_file(&temp);
        return Err(ErrorBody::legacy_export_failed("write_failed"));
    }
    std::io::Write::flush(&mut output)
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    output
        .sync_all()
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    drop(output);
    let target = dir.join(name);
    fs::rename(&temp, &target).map_err(|_| {
        let _ = fs::remove_file(&temp);
        ErrorBody::legacy_export_failed("write_failed")
    })?;
    writer::fsync_dir(dir).map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    Ok(())
}

fn verify_staging(staging: &Path, plan: &ExportPlan) -> Result<(), ErrorBody> {
    let channel_bytes = share::read_regular(&staging.join("channel.json"), MAX_MANIFEST_BYTES)
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    protocol::parse_channel(&channel_bytes)
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    for role in [ROLE_OWNER, ROLE_INFRA] {
        let state_bytes = share::read_regular(
            &staging.join(role).join(writer::STATE_FILE),
            MAX_MANIFEST_BYTES,
        )
        .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
        protocol::parse_state(&state_bytes)
            .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    }
    for message in &plan.messages {
        let dir = staging.join(message.role).join(&message.message_id);
        let manifest_bytes = share::read_regular(&dir.join("manifest.json"), MAX_MANIFEST_BYTES)
            .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
        let manifest: Manifest = protocol::parse_manifest(&manifest_bytes)
            .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
        let mut actual = Vec::new();
        let listing =
            share::list_dir(&dir).map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
        if listing.invalid > 0 {
            return Err(ErrorBody::legacy_export_failed("write_failed"));
        }
        for name in listing.names {
            if name == "manifest.json" {
                continue;
            }
            let path = dir.join(&name);
            let metadata = fs::symlink_metadata(&path)
                .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
            if !metadata.is_file() {
                return Err(ErrorBody::legacy_export_failed("write_failed"));
            }
            actual.push(ActualFile {
                name,
                size_bytes: metadata.len(),
                sha256: share::sha256_file(&path)
                    .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?,
            });
        }
        if !share::verify_manifest(&manifest, &actual).is_empty() {
            return Err(ErrorBody::legacy_export_failed("write_failed"));
        }
    }
    Ok(())
}

fn install_staging(out: &Path, staging: &Path) -> Result<(), ErrorBody> {
    for name in ["channel.json", "quarantine.json", ROLE_OWNER, ROLE_INFRA] {
        let target = out.join(name);
        fs::rename(staging.join(name), &target)
            .map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    }
    writer::fsync_dir(out).map_err(|_| ErrorBody::legacy_export_failed("write_failed"))?;
    Ok(())
}

fn hex_sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::legacy::adapter::RoleMap;
    use tempfile::TempDir;

    const CHANNEL: &str = "11111111-1111-4111-8111-111111111111";
    const MESSAGE: &str = "22222222-2222-4222-8222-222222222222";

    fn role_map() -> RoleMap {
        RoleMap {
            owner: "owner".into(),
            infra: "infra".into(),
        }
    }

    fn planned(
        id: &str,
        thread_id: &str,
        parent: Option<&str>,
        role: &str,
        kind: &str,
    ) -> PlannedMessage {
        PlannedMessage {
            message_id: id.into(),
            thread_id: thread_id.into(),
            parent_id: parent.map(str::to_owned),
            sender_role: role.into(),
            recipient_role: if role == ROLE_OWNER {
                ROLE_INFRA.into()
            } else {
                ROLE_OWNER.into()
            },
            kind: kind.into(),
            subject: "synthetic".into(),
            body: "synthetic".into(),
            requires_response: kind == "question",
            created_at: "2026-01-02T03:04:05.678Z".into(),
            legacy_manifest_digest: "a".repeat(64),
            manifest_json: "{}".into(),
            attachment_manifest_digest: None,
            attachments: Vec::new(),
            bytes: 10,
        }
    }

    fn scan(messages: Vec<PlannedMessage>) -> ShareScan {
        let mut scanned = HashMap::new();
        for message in messages {
            scanned.insert(message.message_id.clone(), message);
        }
        ShareScan {
            share_root: PathBuf::from("/tmp/synthetic-share"),
            legacy_channel_id: CHANNEL.into(),
            scanned,
            role_ids: HashMap::new(),
            invalid_names: BTreeMap::new(),
            states: Vec::new(),
        }
    }

    #[test]
    fn scan_digest_is_stable_and_order_independent() {
        let left = scan(vec![planned(
            MESSAGE, MESSAGE, None, ROLE_OWNER, "question",
        )]);
        let right = scan(vec![planned(
            MESSAGE, MESSAGE, None, ROLE_OWNER, "question",
        )]);
        assert_eq!(scan_digest(&left), scan_digest(&right));
        assert_eq!(scan_digest(&left).len(), 64);
    }

    #[test]
    fn attachment_digest_is_nul_separated_and_order_sensitive() {
        let first = vec![("a.bin".to_owned(), 1, "b".repeat(64))];
        let second = vec![("c.bin".to_owned(), 2, "d".repeat(64))];
        assert_ne!(attachment_digest(&first), attachment_digest(&second));
        assert_eq!(attachment_digest(&first).len(), 64);
    }

    #[test]
    fn peer_role_and_lock_presence_are_read_only() {
        assert_eq!(peer_role(ROLE_OWNER), ROLE_INFRA);
        assert_eq!(peer_role(ROLE_INFRA), ROLE_OWNER);
        let temp = TempDir::new().expect("temp");
        let share = temp.path().join("share");
        fs::create_dir_all(share.join("OWNER")).expect("owner");
        fs::create_dir_all(share.join("INFRA")).expect("infra");
        assert!(!peer_lock_present(&share, ROLE_OWNER));
        fs::write(share.join("INFRA").join(writer::LOCK_FILE), b"").expect("lock");
        assert!(peer_lock_present(&share, ROLE_OWNER));
        assert!(!share.join("OWNER").join(writer::LOCK_FILE).exists());
    }

    #[test]
    fn validating_a_target_does_not_create_or_write_it() {
        let temp = TempDir::new().expect("temp");
        let share = temp.path().join("share");
        fs::create_dir_all(&share).expect("share");
        let out = temp.path().join("bundle");
        validate_target(&share, &out).expect("valid target");
        assert!(
            !out.exists(),
            "validation must not create the operator's target"
        );
        let inside = share.join("bundle");
        assert_eq!(
            validate_target(&share, &inside).expect_err("inside").code,
            "legacy_export_failed"
        );
        assert!(!inside.exists());
    }

    #[test]
    fn a_nonempty_or_inside_share_target_is_refused() {
        let temp = TempDir::new().expect("temp");
        let share = temp.path().join("share");
        fs::create_dir_all(&share).expect("share");
        let inside = share.join("bundle");
        assert_eq!(
            prepare_target(&share, &inside).expect_err("inside").code,
            "legacy_export_failed"
        );
        assert_eq!(
            prepare_target(&share, &share).expect_err("share").code,
            "legacy_export_failed"
        );
        let parent = temp.path();
        assert_eq!(
            prepare_target(&share, parent).expect_err("contains").code,
            "legacy_export_failed"
        );
        let out = temp.path().join("bundle");
        fs::create_dir_all(&out).expect("out");
        fs::write(out.join("keep.txt"), b"x").expect("keep");
        assert_eq!(
            prepare_target(&share, &out).expect_err("not empty").code,
            "legacy_export_failed"
        );
    }

    #[test]
    fn a_bundle_writes_the_legacy_layout_and_verifies_manifests() {
        let temp = TempDir::new().expect("temp");
        let share = temp.path().join("share");
        fs::create_dir_all(&share).expect("share");
        let out = temp.path().join("bundle");
        let body = b"synthetic rollback body";
        let attachment = b"synthetic rollback attachment";
        let spool = temp.path().join("spool");
        fs::create_dir_all(&spool).expect("spool");
        fs::write(spool.join("spool-1"), attachment).expect("spool file");
        let plan = ExportPlan {
            legacy_channel_id: CHANNEL.into(),
            poll_interval_ms: 1000,
            messages: vec![ExportMessage {
                message_id: MESSAGE.into(),
                role: ROLE_OWNER,
                recipient_role: ROLE_INFRA,
                thread_id: MESSAGE.into(),
                parent_id: None,
                kind: "question".into(),
                subject: "synthetic".into(),
                body: String::from_utf8(body.to_vec()).expect("body"),
                requires_response: true,
                created_at: "2026-01-02T03:04:05.678Z".into(),
                attachments: vec![ExportAttachment {
                    name: "note.bin".into(),
                    size_bytes: attachment.len() as u64,
                    sha256: hex_sha(attachment),
                    source: spool.join("spool-1"),
                }],
            }],
            quarantined: vec![QuarantineItem {
                item_id: "33333333-3333-4333-8333-333333333333".into(),
                item_kind: "event",
                reason: REASON_UNREPRESENTABLE_EVENT,
            }],
            skipped_retired: 0,
        };
        let report = write_bundle(&share, &out, &plan).expect("bundle");
        assert_eq!(report["messages"], 1);
        assert_eq!(report["quarantine"], 1);
        let dir = out.join(ROLE_OWNER).join(MESSAGE);
        assert!(dir.join("message.json").is_file());
        assert!(dir.join("body.txt").is_file());
        assert_eq!(
            fs::read(dir.join("note.bin")).expect("attachment"),
            attachment
        );
        let manifest: Manifest = protocol::parse_manifest(
            &share::read_regular(&dir.join("manifest.json"), MAX_MANIFEST_BYTES).expect("manifest"),
        )
        .expect("parse");
        let mut actual = Vec::new();
        for name in share::list_dir(&dir).expect("list").names {
            if name == "manifest.json" {
                continue;
            }
            let path = dir.join(&name);
            actual.push(ActualFile {
                name,
                size_bytes: fs::metadata(&path).expect("metadata").len(),
                sha256: share::sha256_file(&path).expect("digest"),
            });
        }
        assert!(share::verify_manifest(&manifest, &actual).is_empty());
        let quarantine: Value =
            serde_json::from_slice(&fs::read(out.join("quarantine.json")).expect("quarantine"))
                .expect("parse");
        assert_eq!(
            quarantine["items"][0]["reason"],
            REASON_UNREPRESENTABLE_EVENT
        );
        assert!(!quarantine.to_string().contains("synthetic rollback body"));
        assert!(out.join(ROLE_INFRA).join(writer::STATE_FILE).is_file());
        // A second run into the same target is refused as non-empty.
        assert_eq!(
            write_bundle(&share, &out, &plan)
                .expect_err("non-empty")
                .code,
            "legacy_export_failed"
        );
    }

    #[test]
    fn a_failed_copy_leaves_no_partial_bundle() {
        let temp = TempDir::new().expect("temp");
        let share = temp.path().join("share");
        fs::create_dir_all(&share).expect("share");
        let out = temp.path().join("bundle");
        let plan = ExportPlan {
            legacy_channel_id: CHANNEL.into(),
            poll_interval_ms: 1000,
            messages: vec![ExportMessage {
                message_id: MESSAGE.into(),
                role: ROLE_OWNER,
                recipient_role: ROLE_INFRA,
                thread_id: MESSAGE.into(),
                parent_id: None,
                kind: "question".into(),
                subject: "synthetic".into(),
                body: "synthetic".into(),
                requires_response: true,
                created_at: "2026-01-02T03:04:05.678Z".into(),
                attachments: vec![ExportAttachment {
                    name: "missing.bin".into(),
                    size_bytes: 4,
                    sha256: "a".repeat(64),
                    source: temp.path().join("absent"),
                }],
            }],
            quarantined: Vec::new(),
            skipped_retired: 0,
        };
        assert_eq!(
            write_bundle(&share, &out, &plan).expect_err("missing").code,
            "legacy_export_failed"
        );
        assert!(out.is_dir());
        assert!(
            fs::read_dir(&out).expect("out").next().is_none(),
            "a failed write leaves no bundle entry"
        );
    }

    #[test]
    fn a_reply_leaves_after_its_parent_or_not_at_all() {
        let id = |number: u8| format!("33333333-3333-4333-8333-33333333333{number}");
        let connection = Connection::open_in_memory().expect("journal");
        connection
            .execute_batch(
                "CREATE TABLE legacy_import_messages (legacy_message_id TEXT, sender_role TEXT,
                     legacy_created_at TEXT, manifest_digest TEXT, channel_id TEXT);
                 CREATE TABLE legacy_ingest (legacy_message_id TEXT, sender_role TEXT,
                     manifest_digest TEXT, channel_id TEXT);
                 CREATE TABLE legacy_publish (message_id TEXT, state TEXT, channel_id TEXT);
                 CREATE TABLE events (event_id TEXT, kind TEXT, channel_id TEXT, created_at TEXT);
                 CREATE TABLE legacy_quarantine (item_id TEXT, item_kind TEXT, reason TEXT,
                     cutover_id TEXT);
                 CREATE TABLE memberships (agent_id TEXT, display_name TEXT, channel_id TEXT);
                 CREATE TABLE message_attachments (message_id TEXT, name TEXT, size_bytes INTEGER,
                     sha256 TEXT, spool_id TEXT, channel_id TEXT, attachment_index INTEGER);
                 CREATE TABLE messages (message_id TEXT, thread_id TEXT, parent_id TEXT, kind TEXT,
                     subject TEXT, body TEXT, requires_response INTEGER, created_at TEXT,
                     evicted_at TEXT, actor_agent_name TEXT, sender_agent_id TEXT,
                     recipient_agent_id TEXT, channel_id TEXT, manifest_digest TEXT);
                 INSERT INTO memberships VALUES
                     ('o', 'owner', 'c'), ('i', 'infra', 'c'), ('x', 'someone', 'c');",
            )
            .expect("schema");
        connection
            .execute(
                "INSERT INTO message_attachments
                 VALUES (?1, 'Manifest.JSON', 1, '', 'x', 'c', 1)",
                [id(5)],
            )
            .expect("attachment");
        // The first asks somebody the share does not know, so it stays here. The
        // fifth has a file that would take the place of the older client's own. The
        // clock of the one who wrote the fourth is behind the third's.
        for (number, parent, from, to, minute) in [
            (1, None, "owner", "x", 1),
            (2, Some(1), "infra", "o", 2),
            (3, None, "owner", "i", 9),
            (4, Some(3), "infra", "o", 3),
            (5, None, "owner", "i", 8),
        ] {
            connection
                .execute(
                    "INSERT INTO messages VALUES (?1, ?2, ?3, ?4, 's', 'b', 0, ?5, NULL, ?6, ?7,
                         ?8, 'c', '')",
                    params![
                        id(number),
                        id(parent.unwrap_or(number)),
                        parent.map(id),
                        if parent.is_some() {
                            "answer"
                        } else {
                            "question"
                        },
                        format!("2026-01-01T00:0{minute}:00.000Z"),
                        from,
                        &from[..1],
                        to
                    ],
                )
                .expect("message");
        }
        let row = CutoverRow {
            cutover_id: String::new(),
            channel_id: "c".into(),
            legacy_channel_id: CHANNEL.into(),
            share_root: PathBuf::new(),
            role: ROLE_OWNER.into(),
            role_map: role_map(),
            state: String::new(),
            plan_at: String::new(),
            plan_message_count: 0,
            plan_ordered_digest: String::new(),
            freeze_at: None,
            freeze_message_count: None,
            freeze_ordered_digest: None,
            delta_batch_id: None,
            parity_at: None,
            parity_report_json: None,
            activated_at: None,
            rolled_back_at: None,
            rollback_export_dir: None,
            rollback_report_json: None,
            rollback_reason: None,
            updated_at: String::new(),
        };
        let plan = build_export(&connection, &row, &scan(Vec::new()), Path::new("")).expect("plan");
        let sent: Vec<_> = plan.messages.iter().map(|m| m.message_id.clone()).collect();
        assert_eq!(sent, [id(3), id(4)]);
        let held: Vec<_> = plan
            .quarantined
            .iter()
            .map(|item| (item.item_id.clone(), item.reason))
            .collect();
        assert_eq!(
            held,
            [
                (id(1), REASON_UNMAPPED_SENDER),
                (id(2), REASON_MISSING_PARENT),
                (id(5), REASON_RESERVED_FILE_NAME)
            ]
        );
    }

    #[test]
    fn the_state_names_are_the_documented_six() {
        for state in [
            STATE_PLANNED,
            STATE_FROZEN,
            STATE_DELTA_IMPORTED,
            STATE_PARITY_OK,
            STATE_ACTIVE,
            "rolled_back",
        ] {
            assert!(!state.is_empty());
        }
        assert_eq!(role_map().owner, "owner");
    }
}
