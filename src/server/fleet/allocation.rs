//! Transactional sequence allocation and durable replay receipts.

use super::{bounded, db, mobility::Fence};
use crate::server::error::AuthError;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Take {
    name: String,
    count: i64,
    operation_id: String,
}

pub(super) fn valid_key(value: &str, limit: usize) -> bool {
    bounded(value, limit)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._/:-".contains(&byte))
}

pub(super) fn create(
    tx: &Transaction<'_>,
    project: &str,
    name: &str,
    start: i64,
    prefix: &str,
) -> Result<Value, AuthError> {
    if !valid_key(name, 128) || start < 0 || (!prefix.is_empty() && !valid_key(prefix, 32)) {
        return Err(AuthError::InvalidPayload);
    }
    let existing: Option<(String, i64)> = db(tx
        .query_row(
            "SELECT prefix, initial_value FROM fleet_sequence_pools WHERE project_id = ?1 AND name = ?2",
            params![project, name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional())?;
    if let Some((stored_prefix, initial)) = existing {
        if initial != start || stored_prefix != prefix {
            return Err(AuthError::OperationConflict);
        }
    } else {
        let count: i64 = db(tx.query_row(
            "SELECT count(*) FROM fleet_sequence_pools WHERE project_id = ?1",
            [project],
            |row| row.get(0),
        ))?;
        if count >= 500 {
            return Err(AuthError::OrgLimit);
        }
        db(tx.execute(
            "INSERT INTO fleet_sequence_pools VALUES (?1, ?2, ?3, ?4, ?5)",
            params![project, name, prefix, start, start - 1],
        ))?;
    }
    Ok(json!({"name": name, "start": start, "prefix": prefix}))
}

pub(super) fn take(
    tx: &Transaction<'_>,
    project: &str,
    fence: &Fence,
    input: Take,
) -> Result<Value, AuthError> {
    let Take {
        name,
        count,
        operation_id,
    } = input;
    if !valid_key(&name, 128) || !(1..=100).contains(&count) {
        return Err(AuthError::InvalidPayload);
    }
    let (prefix, latest): (String, i64) = db(tx
        .query_row(
            "SELECT prefix, last_value FROM fleet_sequence_pools WHERE project_id = ?1 AND name = ?2",
            params![project, name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional())?
        .ok_or(AuthError::NotFound)?;
    let operation = crate::server::shared_tasks::uuid(&operation_id)?;
    let existing: Option<(i64, i64)> = db(tx
        .query_row(
            "SELECT first_value, last_value FROM fleet_sequence_receipts
             WHERE project_id = ?1 AND pool = ?2 AND role_name = ?3 AND operation_id = ?4",
            params![project, name, fence.role, operation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional())?;
    let (first, last) = if let Some((first, last)) = existing {
        if last - first != count - 1 {
            return Err(AuthError::OperationConflict);
        }
        (first, last)
    } else {
        let last = latest
            .checked_add(count)
            .ok_or(AuthError::SequenceExhausted)?;
        let first = last - (count - 1);
        db(tx.execute(
            "UPDATE fleet_sequence_pools SET last_value = ?3 WHERE project_id = ?1 AND name = ?2",
            params![project, name, last],
        ))?;
        db(tx.execute(
            "INSERT INTO fleet_sequence_receipts VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                project,
                name,
                fence.role,
                operation,
                fence.lease_epoch,
                first,
                last
            ],
        ))?;
        (first, last)
    };
    let labels: Vec<String> = (first..=last)
        .map(|number| {
            if prefix.is_empty() {
                number.to_string()
            } else {
                format!("{prefix}{number:03}")
            }
        })
        .collect();
    Ok(
        json!({"name": name, "first": first, "last": last, "labels": labels, "operation_id": operation}),
    )
}
