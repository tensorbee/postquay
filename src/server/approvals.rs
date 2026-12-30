//! Approval of deletions (F-069).
//!
//! A computer's saved credential proves which computer is calling, not that a
//! person is present: any program running as that user could use it. Archiving,
//! purging, trimming and standing retention therefore need a passkey or password as well.
//!
//! The first attempt is checked in full and then refused with an approval ID.
//! The refusal stores what was asked and a digest of it. A person approves that
//! request in the web app, or an operator does on the server, and repeating the
//! same action succeeds once. A different action has a different digest, so an
//! approval can never be spent on something the person did not see.

use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::tenancy;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// How long a refused action waits for someone to approve it.
pub const REQUEST_SECONDS: u64 = 900;
/// How long an approval stays usable. The preview it covers is kept alive for
/// the same time.
pub const APPROVED_SECONDS: u64 = 600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub approval_id: String,
    pub org_id: String,
    pub account_id: String,
    pub channel_id: String,
    pub action: &'static str,
    /// The preview this action spends, when it has one.
    pub ticket_id: Option<String>,
    pub digest: String,
    /// Names and counts shown to the person; never message text.
    pub summary: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalView {
    pub approval_id: String,
    pub org_id: String,
    pub account_id: String,
    pub person: String,
    pub action: String,
    pub summary: Value,
    pub expires_at: String,
    pub approved: bool,
    pub used: bool,
}

/// Spend the approval for exactly this action, or refuse with a new request.
/// Call it after every other check, so only an action that would otherwise
/// succeed ever asks a person to approve it. The answer is the summary the
/// person saw, for a value that would otherwise be worked out again.
#[allow(clippy::too_many_arguments)] // Each value is shown to or checked for the person.
pub(crate) fn require(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    action: &'static str,
    ticket_id: Option<&str>,
    digest: &str,
    summary: Value,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let now_text = rfc3339_utc(now);
    let spent: Option<String> = transaction
        .query_row(
            "UPDATE approvals SET used_at = ?1
             WHERE approval_id = (
                 SELECT approval_id FROM approvals
                 WHERE account_id = ?2 AND org_id = ?3 AND channel_id = ?4 AND action = ?5
                   AND digest = ?6 AND approved_at IS NOT NULL AND used_at IS NULL
                   AND expires_at > ?1
                 ORDER BY approved_at LIMIT 1)
             RETURNING summary_json",
            params![
                now_text,
                context.account_id,
                context.org.org_id,
                channel_id,
                action,
                digest
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if let Some(summary) = spent {
        return serde_json::from_str(&summary).map_err(|_| AuthError::Internal);
    }
    // Repeating the command while waiting returns the same link.
    let waiting: Option<String> = transaction
        .query_row(
            "SELECT approval_id FROM approvals
             WHERE account_id = ?1 AND org_id = ?2 AND channel_id = ?3 AND action = ?4
               AND digest = ?5 AND approved_at IS NULL AND expires_at > ?6
             ORDER BY created_at DESC LIMIT 1",
            params![
                context.account_id,
                context.org.org_id,
                channel_id,
                action,
                digest,
                now_text
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    Err(AuthError::ApprovalRequired(Box::new(ApprovalRequest {
        approval_id: waiting.unwrap_or_else(|| Uuid::new_v4().to_string()),
        org_id: context.org.org_id.clone(),
        account_id: context.account_id.clone(),
        channel_id: channel_id.to_owned(),
        action,
        ticket_id: ticket_id.map(str::to_owned),
        digest: digest.to_owned(),
        summary,
    })))
}

const PRUNE_EXPIRED_APPROVALS_SQL: &str = "DELETE FROM approvals WHERE approval_id IN (
     SELECT approval_id FROM approvals WHERE expires_at < ?1 ORDER BY expires_at LIMIT 100
 )";

/// Store the request carried by a refusal. The refused action rolled back, so
/// this is its own transaction.
pub fn record<T>(
    connection: &mut Connection,
    result: Result<T, AuthError>,
    now: SystemTime,
) -> Result<T, AuthError> {
    if let Err(AuthError::ApprovalRequired(request)) = &result {
        let now_text = rfc3339_utc(now);
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| AuthError::Internal)?;
        transaction
            .execute(
                PRUNE_EXPIRED_APPROVALS_SQL,
                params![rfc3339_utc(
                    now.checked_sub(Duration::from_secs(86_400))
                        .unwrap_or(SystemTime::UNIX_EPOCH)
                )],
            )
            .map_err(|_| AuthError::Internal)?;
        transaction
            .execute(
                "INSERT INTO approvals
                     (approval_id, org_id, account_id, channel_id, action, ticket_id, digest,
                      summary_json, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(approval_id) DO NOTHING",
                params![
                    request.approval_id,
                    request.org_id,
                    request.account_id,
                    request.channel_id,
                    request.action,
                    request.ticket_id,
                    request.digest,
                    request.summary.to_string(),
                    now_text,
                    rfc3339_utc(now + Duration::from_secs(REQUEST_SECONDS)),
                ],
            )
            .map_err(|_| AuthError::Internal)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
    }
    result
}

pub fn view(connection: &Connection, approval_id: &str) -> Result<ApprovalView, AuthError> {
    select(connection, "p.approval_id = ?1", params![approval_id])?
        .pop()
        .ok_or(AuthError::NotFound)
}

/// Requests one person still has to decide, newest first.
pub fn waiting(
    connection: &Connection,
    org_id: &str,
    account_id: &str,
    now_text: &str,
) -> Result<Vec<ApprovalView>, AuthError> {
    select(
        connection,
        "p.org_id = ?1 AND p.account_id = ?2 AND p.approved_at IS NULL AND p.expires_at > ?3
         ORDER BY p.created_at DESC LIMIT 20",
        params![org_id, account_id, now_text],
    )
}

fn select(
    connection: &Connection,
    filter: &'static str,
    parameters: &[&dyn rusqlite::ToSql],
) -> Result<Vec<ApprovalView>, AuthError> {
    let mut statement = connection
        .prepare(&format!(
            "SELECT p.approval_id, p.org_id, p.account_id, COALESCE(a.username, a.subject),
                    p.action, p.summary_json, p.expires_at, p.approved_at IS NOT NULL,
                    p.used_at IS NOT NULL
             FROM approvals p JOIN accounts a ON a.account_id = p.account_id
             WHERE {filter}"
        ))
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(parameters, |row| {
            let summary: String = row.get(5)?;
            Ok(ApprovalView {
                approval_id: row.get(0)?,
                org_id: row.get(1)?,
                account_id: row.get(2)?,
                person: row.get(3)?,
                action: row.get(4)?,
                summary: serde_json::from_str(&summary).unwrap_or(Value::Null),
                expires_at: row.get(6)?,
                approved: row.get(7)?,
                used: row.get(8)?,
            })
        })
        .map_err(|_| AuthError::Internal)?;
    rows.collect::<Result<_, _>>()
        .map_err(|_| AuthError::Internal)
}

/// How somebody proved that a person is present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Passkey,
    Password,
    /// The operator, on the server itself.
    Server,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Self::Passkey => "passkey",
            Self::Password => "password",
            Self::Server => "server",
        }
    }
}

/// Approve one waiting request. `account_id` is the person who just used their
/// passkey; `None` is the operator on the server itself.
pub fn approve(
    connection: &mut Connection,
    approval_id: &str,
    account_id: Option<&str>,
    now: SystemTime,
) -> Result<ApprovalView, AuthError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let method = if account_id.is_some() {
        Method::Passkey
    } else {
        Method::Server
    };
    let view = approve_in(&transaction, approval_id, account_id, method, now)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(view)
}

pub(crate) fn approve_in(
    transaction: &Transaction<'_>,
    approval_id: &str,
    account_id: Option<&str>,
    method: Method,
    now: SystemTime,
) -> Result<ApprovalView, AuthError> {
    let request = view(transaction, approval_id)?;
    if account_id.is_some_and(|account_id| account_id != request.account_id) {
        return Err(AuthError::NotFound);
    }
    let now_text = rfc3339_utc(now);
    if request.used {
        return Err(AuthError::StalePreview { reason: "consumed" });
    }
    if request.expires_at <= now_text {
        return Err(AuthError::StalePreview { reason: "expired" });
    }
    let expires_at = rfc3339_utc(now + Duration::from_secs(APPROVED_SECONDS));
    transaction
        .execute(
            "UPDATE approvals SET approved_at = ?1, expires_at = ?2, method = ?3
             WHERE approval_id = ?4",
            params![now_text, expires_at, method.as_str(), approval_id],
        )
        .map_err(|_| AuthError::Internal)?;
    // The preview must outlive the time it takes to approve and repeat the
    // command. Its generation and revision checks still apply.
    for sql in [
        "UPDATE lifecycle_tickets SET expires_at = MAX(expires_at, ?1)
         WHERE consumed_at IS NULL
           AND ticket_id = (SELECT ticket_id FROM approvals WHERE approval_id = ?2)",
        "UPDATE retention_previews SET expires_at = MAX(expires_at, ?1)
         WHERE consumed_at IS NULL
           AND preview_id = (SELECT ticket_id FROM approvals WHERE approval_id = ?2)",
    ] {
        transaction
            .execute(sql, params![expires_at, approval_id])
            .map_err(|_| AuthError::Internal)?;
    }
    tenancy::write_audit(
        transaction,
        &request.org_id,
        account_id,
        "action_approve",
        Some(&request.account_id),
        None,
        &now_text,
    )?;
    view(transaction, approval_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::people::{self, SetupInput};
    use crate::server::test_support::migrated_connection;
    use serde_json::json;

    const CHANNEL: &str = "00000000-0000-4000-8000-0000000000c1";

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
    }

    fn person() -> (Connection, AuthContext) {
        let mut connection = migrated_connection();
        let input = SetupInput {
            organisation: "Acme".to_owned(),
            person: "Sam".to_owned(),
            public_origin: None,
        };
        let outcome = people::setup(&mut connection, &input, at(0)).expect("setup");
        let context = AuthContext {
            org: OrgContext {
                org_id: outcome.org_id,
                name: "Acme".to_owned(),
                role: OrgRole::Admin,
                kind: OrgKind::Human,
            },
            account_id: outcome.account_id,
            device_id: "device".to_owned(),
            credential_id: "credential".to_owned(),
            token_hash: None,
            expires_at: String::new(),
        };
        (connection, context)
    }

    /// Ask for one action the way a handler does. `Err` carries the request ID.
    fn ask(
        connection: &mut Connection,
        context: &AuthContext,
        digest: &str,
        seconds: u64,
    ) -> Result<(), String> {
        let transaction = connection.transaction().expect("transaction");
        let result = require(
            &transaction,
            context,
            CHANNEL,
            "archive",
            None,
            digest,
            json!({"channel": "pilot"}),
            at(seconds),
        );
        match &result {
            Ok(_) => transaction.commit().expect("commit"),
            Err(_) => drop(transaction),
        }
        match record(connection, result, at(seconds)) {
            Ok(_) => Ok(()),
            Err(AuthError::ApprovalRequired(request)) => Err(request.approval_id),
            Err(error) => panic!("{error:?}"),
        }
    }

    #[test]
    fn an_approval_allows_exactly_what_was_shown_once() {
        let (mut connection, context) = person();
        let id = ask(&mut connection, &context, "a", 0).expect_err("asks first");
        assert_eq!(ask(&mut connection, &context, "a", 5), Err(id.clone()));
        let shown = waiting(
            &connection,
            &context.org.org_id,
            &context.account_id,
            &rfc3339_utc(at(5)),
        )
        .expect("waiting");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].summary["channel"], "pilot");

        let view = approve(&mut connection, &id, Some(&context.account_id), at(10)).expect("yes");
        assert!(view.approved && !view.used);
        let other = ask(&mut connection, &context, "b", 11).expect_err("another action");
        assert_ne!(other, id);
        assert_eq!(ask(&mut connection, &context, "a", 12), Ok(()));
        assert!(ask(&mut connection, &context, "a", 13).is_err(), "spent");
        assert_eq!(
            approve(&mut connection, &id, None, at(14)).err(),
            Some(AuthError::StalePreview { reason: "consumed" })
        );
    }

    #[test]
    fn requests_and_approvals_expire() {
        let (mut connection, context) = person();
        let late = ask(&mut connection, &context, "a", 0).expect_err("asks");
        assert_eq!(
            approve(&mut connection, &late, None, at(REQUEST_SECONDS)).err(),
            Some(AuthError::StalePreview { reason: "expired" })
        );
        let id = ask(&mut connection, &context, "a", 1_000).expect_err("asks again");
        assert_ne!(id, late);
        approve(&mut connection, &id, None, at(1_000)).expect("approve");
        assert!(ask(&mut connection, &context, "a", 1_000 + APPROVED_SECONDS).is_err());
    }

    #[test]
    fn only_the_person_who_asked_can_approve_in_the_browser() {
        let (mut connection, context) = person();
        let id = ask(&mut connection, &context, "a", 0).expect_err("asks");
        assert_eq!(
            approve(&mut connection, &id, Some("someone-else"), at(1)).err(),
            Some(AuthError::NotFound)
        );
        assert!(ask(&mut connection, &context, "a", 2).is_err());
        approve(&mut connection, &id, None, at(3)).expect("the operator can");
        // Someone else asking for the same thing gets no use of it.
        let mut other = context.clone();
        other.account_id = "someone-else".to_owned();
        let transaction = connection.transaction().expect("transaction");
        assert!(
            require(
                &transaction,
                &other,
                CHANNEL,
                "archive",
                None,
                "a",
                json!({}),
                at(4)
            )
            .is_err()
        );
    }

    #[test]
    fn cycle48_approvals_prune_uses_expiry_index_and_bounds_batch() {
        let (mut connection, context) = person();
        let mut stmt = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {PRUNE_EXPIRED_APPROVALS_SQL}"))
            .expect("prepare");
        let plan = stmt
            .query_map(params!["2026-01-01T00:00:00Z"], |row| {
                row.get::<_, String>(3)
            })
            .expect("plan")
            .map(|r| r.expect("row"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan.contains("approvals_by_expiry") && !plan.contains("SCAN approvals"),
            "PRUNE_EXPIRED_APPROVALS_SQL must use approvals_by_expiry:\n{plan}"
        );
        drop(stmt);

        // Seed 105 expired rows; a single `record` call prunes at most 100 and
        // inserts 1 fresh row atomically, leaving 6 rows.
        for i in 0..105 {
            let id = format!("00000000-0000-4000-8000-{i:012}");
            connection
                .execute(
                    "INSERT INTO approvals
                         (approval_id, org_id, account_id, channel_id, action, ticket_id, digest,
                          summary_json, created_at, expires_at)
                     VALUES (?1, ?2, ?3, ?4, 'archive', NULL, ?5, '{}', '2020-01-01T00:00:00Z', '2020-01-01T00:15:00Z')",
                    params![id, context.org.org_id, context.account_id, CHANNEL, format!("d{i}")],
                )
                .expect("seed expired approval");
        }
        let _ = ask(&mut connection, &context, "fresh", 100_000).expect_err("refusal");
        let remaining: i64 = connection
            .query_row("SELECT COUNT(*) FROM approvals", [], |row| row.get(0))
            .expect("count");
        assert_eq!(remaining, 6, "prune must delete at most 100 expired rows");
    }
}
