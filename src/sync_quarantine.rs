//! Durable client quarantine for obsolete operations (F-042).
//!
//! A restored server can report a head or generation behind this device's
//! cursor, or a channel can be confirmed purged. In both cases the daemon moves
//! every queued, uncertain and held row into `sync_quarantine` in one journal
//! transaction, outside the sync queue. Quarantined rows are never replayed
//! automatically: an operator exports or discards them explicitly. Spool files
//! and `upload_progress` rows are preserved until that disposition.
//!
//! The module also records the regression rewind: local events above the
//! restored head are deleted (they collide with reused sequence numbers), the
//! cursor is moved to the first visible sequence and a snapshot rebuild is
//! scheduled. Local accepted messages, receipts and history are kept.

use crate::domain::ErrorBody;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

/// Why a row was quarantined. `channel_purged` is added by S7-R7; the two
/// regression reasons distinguish a head regression from a generation one.
pub const SERVER_REGRESSION: &str = "server_regression";
pub const GENERATION_REGRESSION: &str = "generation_regression";
pub const CHANNEL_PURGED: &str = "channel_purged";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuarantineReport {
    pub queued: usize,
    pub uncertain: usize,
    pub held: usize,
    pub events_deleted: usize,
}

impl QuarantineReport {
    pub fn total(&self) -> usize {
        self.queued + self.uncertain + self.held
    }
}

fn journal_error() -> ErrorBody {
    ErrorBody::new(
        "local_record_failed",
        false,
        "The local journal could not record the quarantine.",
    )
}

/// Move every queued, uncertain and held row into `sync_quarantine`, delete
/// local events above `server_head` and rewind the cursor for a snapshot
/// rebuild. The channel's generation is lowered to the restored server's value
/// in the same statement that records `server_regression`, which the schema-12
/// trigger permits. The caller schedules the snapshot fetch.
pub fn quarantine_regression(
    connection: &mut Connection,
    channel_id: &str,
    device_id: &str,
    server_head: i64,
    server_generation: i64,
    reason: &str,
) -> Result<QuarantineReport, ErrorBody> {
    if !matches!(reason, SERVER_REGRESSION | GENERATION_REGRESSION) {
        return Err(ErrorBody::new(
            "invalid_request",
            false,
            "The regression reason is not supported.",
        ));
    }
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    let report = quarantine_rows(&transaction, channel_id, reason)?;
    crate::shared_task_local::hold_channel_work(&transaction, channel_id, None, SERVER_REGRESSION)?;
    let events_deleted = transaction
        .execute(
            "DELETE FROM events WHERE channel_id = ?1 AND sequence > ?2",
            params![channel_id, server_head],
        )
        .map_err(|_| journal_error())?;
    let visible =
        crate::sync::first_visible(&transaction, channel_id).map_err(|_| journal_error())?;
    // Rewind to the member's first visible sequence, but never above the
    // restored head: a member who joined after the restored snapshot would
    // otherwise immediately re-trigger a regression against a head they can
    // never reach.
    let rewind = (visible - 1).max(0).min(server_head.max(0));
    transaction
        .execute(
            "UPDATE sync_cursors
             SET last_seq = ?3, snapshot_head = NULL, snapshot_generation = NULL,
                 state = 'snapshot', last_error = ?4,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1 AND device_id = ?2",
            params![channel_id, device_id, rewind, SERVER_REGRESSION],
        )
        .map_err(|_| journal_error())?;
    // A restored server's generation is authoritative after a regression. The
    // schema-12 trigger only permits this decrease with the marker set in the
    // same statement. Its removals are read again from the first one: it reuses
    // the numbers above its backup, and applying one twice changes nothing.
    transaction
        .execute(
            "UPDATE channels
             SET generation = ?2, last_error = ?3,
                 retention_revision = 0, retirement_applied_revision = 0,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1",
            params![channel_id, server_generation, SERVER_REGRESSION],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;
    Ok(QuarantineReport {
        events_deleted,
        ..report
    })
}

/// Move every queued, uncertain and held row of a confirmed purged channel into
/// `sync_quarantine` with `channel_purged`. The caller performs the stop,
/// unbind and observed-state update in the same transaction through
/// `bindings::apply_purged`.
pub fn quarantine_purged(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
) -> Result<QuarantineReport, ErrorBody> {
    crate::shared_task_local::hold_channel_work(transaction, channel_id, None, CHANNEL_PURGED)?;
    quarantine_rows(transaction, channel_id, CHANNEL_PURGED)
}

fn quarantine_rows(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
    reason: &str,
) -> Result<QuarantineReport, ErrorBody> {
    // In the order they were written, which an export keeps: what is set aside or
    // in doubt keeps the younger messages of its conversation waiting.
    let held = transaction
        .execute(
            "INSERT OR REPLACE INTO sync_quarantine
             (channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, payload, staged_files, source_state, original_reason, reason,
              quarantined_at, may_have_arrived)
             SELECT channel_id, sender_agent_id, operation_id, message_id, generation,
                    digest, payload,
                    CASE WHEN json_valid(payload)
                         THEN COALESCE(json_extract(payload, '$.staged_files'), '[]')
                         ELSE '[]' END,
                    'held', reason, ?2,
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), may_have_arrived
             FROM held_drafts
             WHERE channel_id = ?1 ORDER BY rowid",
            params![channel_id, reason],
        )
        .map_err(|_| journal_error())?;
    let uncertain = transaction
        .execute(
            "INSERT OR REPLACE INTO sync_quarantine
             (channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, payload, staged_files, source_state, original_reason, reason,
              quarantined_at, may_have_arrived)
             SELECT channel_id, sender_agent_id, operation_id, message_id, generation,
                    digest, payload, staged_files, 'uncertain', state, ?2,
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), 1
             FROM outbox
             WHERE +channel_id = ?1 AND state = 'uncertain' ORDER BY rowid",
            params![channel_id, reason],
        )
        .map_err(|_| journal_error())?;
    let queued = transaction
        .execute(
            "INSERT OR REPLACE INTO sync_quarantine
             (channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, payload, staged_files, source_state, original_reason, reason,
              quarantined_at, may_have_arrived)
             SELECT channel_id, sender_agent_id, operation_id, message_id, generation,
                    digest, payload, staged_files, 'queued', state, ?2,
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), may_have_arrived
             FROM outbox
             WHERE +channel_id = ?1 AND state = 'queued' ORDER BY rowid",
            params![channel_id, reason],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "DELETE FROM outbox WHERE +channel_id = ?1 AND state IN ('queued','uncertain')",
            params![channel_id],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "DELETE FROM held_drafts WHERE channel_id = ?1",
            params![channel_id],
        )
        .map_err(|_| journal_error())?;
    Ok(QuarantineReport {
        queued,
        uncertain,
        held,
        events_deleted: 0,
    })
}

/// One quarantined row by full operation ID. Used by `queue discard` and
/// `queue resubmit`; the payload is never returned to a caller.
pub fn find(
    connection: &Connection,
    operation_id: &str,
) -> Result<Option<(String, String)>, ErrorBody> {
    connection
        .query_row(
            "SELECT channel_id, reason FROM sync_quarantine WHERE operation_id = ?1",
            params![operation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| journal_error())
}

/// Delete one quarantined row and its upload progress so a later reclaim can
/// remove the spool copies. Returns the channel and reason for the answer.
pub fn discard(
    connection: &mut Connection,
    operation_id: &str,
) -> Result<Option<(String, String)>, ErrorBody> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    let row: Option<(String, String, String)> = transaction
        .query_row(
            "SELECT channel_id, sender_agent_id, reason FROM sync_quarantine
             WHERE operation_id = ?1",
            params![operation_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let Some((channel_id, sender_agent_id, reason)) = row else {
        transaction.commit().map_err(|_| journal_error())?;
        return Ok(None);
    };
    transaction
        .execute(
            "DELETE FROM sync_quarantine WHERE operation_id = ?1",
            params![operation_id],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "DELETE FROM upload_progress
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
            params![channel_id, sender_agent_id, operation_id],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;
    Ok(Some((channel_id, reason)))
}

/// Count the quarantined rows for one channel. Cache removal is allowed only
/// once this is zero (S7-R7).
pub fn count(connection: &Connection, channel_id: &str) -> Result<i64, ErrorBody> {
    connection
        .query_row(
            "SELECT COUNT(*) FROM sync_quarantine WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;
    use rusqlite::params;

    const CHANNEL: &str = "00000000-0000-4000-8000-0000000000c1";
    const AGENT: &str = "00000000-0000-4000-8000-0000000000a1";
    const DEVICE: &str = "00000000-0000-4000-8000-0000000000d1";
    const TIMESTAMP: &str = "2026-01-01T00:00:00Z";

    fn seed(journal: &Journal) {
        let connection = journal.connection();
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES (?1, 5, 'remote', 'running', 'connected', 0, ?2, ?2)",
                params![CHANNEL, TIMESTAMP],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'infra', ?2)",
                params![AGENT, TIMESTAMP],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO memberships
                 (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
                 VALUES (?1, ?2, 'infra', ?3, 1, 'remote_self')",
                params![CHANNEL, AGENT, TIMESTAMP],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO sync_cursors
                 (channel_id, device_id, last_seq, snapshot_head, state, last_error, updated_at)
                 VALUES (?1, ?2, 9, NULL, 'idle', NULL, ?3)",
                params![CHANNEL, DEVICE, TIMESTAMP],
            )
            .unwrap();
        for seq in 1..=9 {
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 5, ?5, '{}')",
                    params![
                        CHANNEL,
                        seq,
                        uuid::Uuid::new_v4().to_string(),
                        AGENT,
                        TIMESTAMP
                    ],
                )
                .unwrap();
        }
        connection
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 5, 'digest', '[]', 'queued', ?5, ?5)",
                params![
                    CHANNEL,
                    AGENT,
                    "00000000-0000-4000-8000-0000000000f1",
                    "00000000-0000-4000-8000-0000000000e1",
                    TIMESTAMP
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 5, 'digest', '[]', 'uncertain', ?5, ?5)",
                params![
                    CHANNEL,
                    AGENT,
                    "00000000-0000-4000-8000-0000000000f2",
                    "00000000-0000-4000-8000-0000000000e2",
                    TIMESTAMP
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, reason, held_at)
                 VALUES (?1, ?2, ?3, ?4, 5, 'digest', '{}', 'stale_generation', ?5)",
                params![
                    CHANNEL,
                    AGENT,
                    "00000000-0000-4000-8000-0000000000f3",
                    "00000000-0000-4000-8000-0000000000e3",
                    TIMESTAMP
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, sender_agent_id, kind, subject, body, created_at)
                 VALUES (?1, '00000000-0000-4000-8000-0000000000e9',
                         '00000000-0000-4000-8000-0000000000e9', ?2, 'status', 's', 'b', ?3)",
                params![CHANNEL, AGENT, TIMESTAMP],
            )
            .unwrap();
    }

    #[test]
    fn a_regression_quarantines_every_pending_row_and_keeps_local_history() {
        let mut journal = Journal::open_in_memory().unwrap();
        seed(&journal);
        let binding = uuid::Uuid::new_v4().to_string();
        let db = journal.connection();
        db.execute(
            "INSERT INTO bindings (binding_id, channel_id, agent_id, canonical_root, created_at)
             VALUES (?1, ?2, ?3, '/synthetic', ?4)",
            params![binding, CHANNEL, AGENT, TIMESTAMP],
        )
        .unwrap();
        db.execute(
            "INSERT INTO tasks (channel_id, task_id, title, goal) VALUES (?1, 'task', 'Task', 'Goal')",
            [CHANNEL],
        )
        .unwrap();
        db.execute(
            "INSERT INTO task_publications
                (channel_id, task_id, destination_binding_id, profile_id, remote_channel_id,
                 generation, operation_id, payload_json, state, created_at)
             VALUES (?1, 'task', ?2, 'profile', 'remote', 5, 'publish', '{}', 'pending', ?3)",
            params![CHANNEL, binding, TIMESTAMP],
        )
        .unwrap();
        db.execute(
            "INSERT INTO shared_task_outbox (channel_id, agent_id, binding_id, task_id, operation_id,
                payload_digest, generation, request_json, state, saved_at)
             VALUES (?1, ?2, ?3, 'task', 'update', 'digest', 5, '{}', 'uncertain', ?4)",
            params![CHANNEL, AGENT, binding, TIMESTAMP],
        )
        .unwrap();
        let report = quarantine_regression(
            journal.connection_mut(),
            CHANNEL,
            DEVICE,
            4,
            2,
            SERVER_REGRESSION,
        )
        .expect("quarantine");
        assert_eq!(report.queued, 1);
        assert_eq!(report.uncertain, 1);
        assert_eq!(report.held, 1);
        assert_eq!(report.events_deleted, 5);
        let connection = journal.connection();
        assert_eq!(count(connection, CHANNEL).unwrap(), 3);
        let held_publication = crate::task_publication::state(connection, CHANNEL, "task")
            .unwrap()
            .unwrap();
        assert_eq!(held_publication["state"], "held");
        assert_eq!(held_publication["reason"], SERVER_REGRESSION);
        let held_update =
            crate::shared_task_local::own_updates(connection, CHANNEL, AGENT, "task").unwrap();
        assert_eq!(held_update[0]["sync_state"], "held");
        assert_eq!(held_update[0]["reason"], SERVER_REGRESSION);
        let earlier_reply = serde_json::json!({
            "task_id": "task", "operation_id": "publish", "generation": 5,
            "first_order": 1, "last_order": 2
        });
        assert!(
            crate::task_publication::accept_receipt(
                connection,
                "publish",
                "task",
                5,
                &earlier_reply
            )
            .is_err()
        );
        assert_eq!(
            crate::task_publication::state(connection, CHANNEL, "task")
                .unwrap()
                .unwrap(),
            held_publication
        );
        let reasons: Vec<String> = {
            let mut statement = connection
                .prepare("SELECT reason FROM sync_quarantine ORDER BY operation_id")
                .unwrap();
            statement
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(reasons, vec![SERVER_REGRESSION; 3]);
        let (generation, last_error): (i64, Option<String>) = connection
            .query_row(
                "SELECT generation, last_error FROM channels WHERE channel_id = ?1",
                params![CHANNEL],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            generation, 2,
            "the restored generation wins after a regression"
        );
        assert_eq!(last_error.as_deref(), Some(SERVER_REGRESSION));
        let (last_seq, state): (i64, String) = connection
            .query_row(
                "SELECT last_seq, state FROM sync_cursors WHERE channel_id = ?1",
                params![CHANNEL],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(last_seq, 0);
        assert_eq!(state, "snapshot");
        let events: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM events WHERE channel_id = ?1",
                params![CHANNEL],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(events, 4, "events above the restored head are deleted");
        let messages: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
                params![CHANNEL],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(messages, 1, "local accepted messages are kept");
        let outbox: i64 = connection
            .query_row("SELECT COUNT(*) FROM outbox", [], |row| row.get(0))
            .unwrap();
        assert_eq!(outbox, 0);
        let held: i64 = connection
            .query_row("SELECT COUNT(*) FROM held_drafts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(held, 0);
    }

    #[test]
    fn a_rewind_never_leaves_the_cursor_above_the_restored_head() {
        let mut journal = Journal::open_in_memory().unwrap();
        seed(&journal);
        // A member who joined after the restored snapshot would otherwise be
        // rewound to visible_from_seq - 1, which is still above the head and
        // would re-trigger a regression forever.
        journal
            .connection()
            .execute(
                "UPDATE memberships SET visible_from_seq = 9 WHERE channel_id = ?1",
                params![CHANNEL],
            )
            .unwrap();
        let report = quarantine_regression(
            journal.connection_mut(),
            CHANNEL,
            DEVICE,
            4,
            2,
            SERVER_REGRESSION,
        )
        .expect("quarantine");
        assert_eq!(report.queued, 1);
        let last_seq: i64 = journal
            .connection()
            .query_row(
                "SELECT last_seq FROM sync_cursors WHERE channel_id = ?1",
                params![CHANNEL],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(last_seq, 4, "the restored head bounds the rewind");
    }

    #[test]
    fn a_generation_regression_uses_the_generation_reason() {
        let mut journal = Journal::open_in_memory().unwrap();
        seed(&journal);
        journal
            .connection()
            .execute(
                "UPDATE channels SET retention_revision = 5, retirement_applied_revision = 5",
                [],
            )
            .unwrap();
        let report = quarantine_regression(
            journal.connection_mut(),
            CHANNEL,
            DEVICE,
            9,
            2,
            GENERATION_REGRESSION,
        )
        .expect("quarantine");
        let applied = crate::sync::local_retirement_applied_revision(journal.connection(), CHANNEL);
        assert_eq!(applied.unwrap(), 0, "its removals are read again");
        assert_eq!(report.events_deleted, 0);
        let reason: String = journal
            .connection()
            .query_row("SELECT reason FROM sync_quarantine LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(reason, GENERATION_REGRESSION);
    }

    #[test]
    fn a_purge_quarantines_rows_without_deleting_history() {
        let mut journal = Journal::open_in_memory().unwrap();
        seed(&journal);
        let transaction = journal
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let report = quarantine_purged(&transaction, CHANNEL).expect("quarantine");
        transaction.commit().unwrap();
        assert_eq!(report.total(), 3);
        let connection = journal.connection();
        let reason: String = connection
            .query_row("SELECT reason FROM sync_quarantine LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(reason, CHANNEL_PURGED);
        let events: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM events WHERE channel_id = ?1",
                params![CHANNEL],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(events, 9, "purge quarantine keeps readable history");
    }

    #[test]
    fn a_held_send_keeps_its_files_through_quarantine() {
        let mut journal = Journal::open_in_memory().unwrap();
        seed(&journal);
        let staged = r#"[{"spool_id":"s1"}]"#;
        journal
            .connection()
            .execute(
                "UPDATE held_drafts SET payload = json_object('staged_files', json(?1))",
                params![staged],
            )
            .unwrap();
        let transaction = journal.connection_mut().transaction().unwrap();
        quarantine_purged(&transaction, CHANNEL).unwrap();
        transaction.commit().unwrap();
        let kept: String = journal
            .connection()
            .query_row(
                "SELECT staged_files FROM sync_quarantine WHERE source_state = 'held'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kept, staged);
    }

    #[test]
    fn discard_removes_one_quarantined_row_and_its_upload_progress() {
        let mut journal = Journal::open_in_memory().unwrap();
        seed(&journal);
        quarantine_regression(
            journal.connection_mut(),
            CHANNEL,
            DEVICE,
            4,
            2,
            SERVER_REGRESSION,
        )
        .unwrap();
        let discarded = discard(
            journal.connection_mut(),
            "00000000-0000-4000-8000-0000000000f1",
        )
        .unwrap();
        assert_eq!(
            discarded,
            Some((CHANNEL.to_owned(), SERVER_REGRESSION.to_owned()))
        );
        assert_eq!(count(journal.connection(), CHANNEL).unwrap(), 2);
    }
}
