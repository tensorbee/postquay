//! Durable work ownership for one conversation thread (F-033).
//!
//! Work ownership is separate from execution leases and immutable authorship.
//! `work_id` is the thread root's message ID. A committed root `question`
//! starts one row at revision 1 with the recipient as holder, or NULL for a
//! broadcast. A standalone `status` starts an informational thread and has no
//! row. Later stories move or clear the row; this module only creates and reads
//! it.

use crate::server::error::AuthError;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

/// The first revision of a freshly created work row.
pub const INITIAL_REVISION: i64 = 1;

/// Insert the initial work row for a committed root question. It runs in the
/// same transaction as the message, its event and its receipt.
pub fn insert_root_question(
    transaction: &Transaction<'_>,
    channel_id: &str,
    work_id: &str,
    holder_agent_id: Option<&str>,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "INSERT INTO work_assignments
             (channel_id, work_id, holder_agent_id, revision, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![
                channel_id,
                work_id,
                holder_agent_id,
                INITIAL_REVISION,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Whether a message in a thread whose work nobody holds is there for everybody,
/// although it names a recipient. After a question to one agent went back to the
/// queue it is. After one that was asked of everybody it is only when its
/// recipient, who held the work for a while, is gone. What was sent to the
/// requester stays theirs.
pub fn is_open_to_others(
    connection: &Connection,
    channel_id: &str,
    recipient: &str,
    requester: &str,
    asked_of_one: bool,
) -> Result<bool, AuthError> {
    if recipient == requester {
        return Ok(false);
    }
    if asked_of_one {
        return Ok(true);
    }
    connection
        .query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM channel_agents
             WHERE channel_id = ?1 AND agent_id = ?2 AND state = 'active')",
            [channel_id, recipient],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

/// Read the current work holder. The outer `None` means the thread has no work
/// row (a standalone status or a thread created before schema 008); the inner
/// `None` means the work is unassigned.
pub fn holder(
    connection: &Connection,
    channel_id: &str,
    work_id: &str,
) -> Result<Option<Option<String>>, AuthError> {
    connection
        .query_row(
            "SELECT holder_agent_id FROM work_assignments
             WHERE channel_id = ?1 AND work_id = ?2",
            params![channel_id, work_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::migrated_connection;
    use rusqlite::params;

    fn channel(connection: &Connection) -> String {
        crate::server::test_support::fixture_channel(connection)
    }

    fn agent(connection: &Connection, channel: &str) -> String {
        let account = uuid::Uuid::new_v4().to_string();
        let agent = uuid::Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', 'subject', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![account],
            )
            .expect("account");
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![agent, channel, account],
            )
            .expect("agent");
        agent
    }

    fn message(connection: &Connection, channel: &str, sender: &str, kind: &str) -> String {
        let message = uuid::Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, ?4, 0, '', '', '2026-01-01T00:00:00Z')",
                params![channel, message, sender, kind],
            )
            .expect("message");
        message
    }

    #[test]
    fn inserts_and_reads_the_initial_holder() {
        let mut connection = migrated_connection();
        let channel = channel(&connection);
        let agent = agent(&connection, &channel);
        let message_id = message(&connection, &channel, &agent, "question");
        let transaction = connection.transaction().expect("transaction");
        insert_root_question(
            &transaction,
            &channel,
            &message_id,
            Some(&agent),
            "2026-01-01T00:00:00Z",
        )
        .expect("work row");
        transaction.commit().expect("commit");
        assert_eq!(
            holder(&connection, &channel, &message_id).expect("holder"),
            Some(Some(agent))
        );
        let (revision, created): (i64, String) = connection
            .query_row(
                "SELECT revision, created_at FROM work_assignments
                 WHERE channel_id = ?1 AND work_id = ?2",
                params![channel, message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("row");
        assert_eq!(revision, INITIAL_REVISION);
        assert_eq!(created, "2026-01-01T00:00:00Z");
    }

    #[test]
    fn a_broadcast_root_keeps_a_null_holder() {
        let mut connection = migrated_connection();
        let channel = channel(&connection);
        let agent = agent(&connection, &channel);
        let message_id = message(&connection, &channel, &agent, "question");
        let transaction = connection.transaction().expect("transaction");
        insert_root_question(
            &transaction,
            &channel,
            &message_id,
            None,
            "2026-01-01T00:00:00Z",
        )
        .expect("work row");
        transaction.commit().expect("commit");
        assert_eq!(
            holder(&connection, &channel, &message_id).expect("holder"),
            Some(None)
        );
    }

    #[test]
    fn a_thread_without_a_row_is_distinct_from_an_unassigned_row() {
        let connection = migrated_connection();
        let channel = channel(&connection);
        assert_eq!(
            holder(&connection, &channel, &uuid::Uuid::new_v4().to_string()).expect("holder"),
            None
        );
    }
}
