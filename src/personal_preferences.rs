//! Local-user preferences, separate from project data and agent requests.
use crate::{bindings, domain::ErrorBody};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

const MAX_PREFERENCES: usize = 64;
pub(crate) const NAME_BYTES: usize = 64;
pub(crate) const VALUE_BYTES: usize = 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Save {
    preference_id: Option<String>,
    name: String,
    value: String,
    pinned: bool,
    expected_revision: i64,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_BYTES
        && name.trim() == name
        && !name.chars().any(char::is_control)
}

fn journal_error(_: rusqlite::Error) -> ErrorBody {
    bindings::journal_error()
}

fn changed() -> ErrorBody {
    ErrorBody::new(
        "stale_revision",
        false,
        "This preference changed. Refresh the list.",
    )
}

pub(crate) fn list(db: &Connection) -> Result<Value, ErrorBody> {
    let mut statement = db.prepare(
        "SELECT preference_id, name, value, pinned, revision FROM personal_preferences ORDER BY pinned DESC, name",
    ).map_err(journal_error)?;
    let preferences = statement
        .query_map([], |row| {
            Ok(json!({
                "preference_id": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?, "value": row.get::<_, String>(2)?,
                "pinned": row.get::<_, bool>(3)?, "revision": row.get::<_, i64>(4)?,
            }))
        })
        .map_err(journal_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(journal_error)?;
    Ok(json!({"preferences": preferences}))
}

pub(crate) fn save(db: &mut Connection, input: Save) -> Result<Value, ErrorBody> {
    if !valid_name(&input.name)
        || input.value.trim().is_empty()
        || input.value.len() > VALUE_BYTES
        || input.value.chars().any(char::is_control)
        || input.expected_revision < 0
        || (input.expected_revision == 0) == input.preference_id.is_some()
    {
        return Err(ErrorBody::invalid_payload());
    }
    let next = input
        .expected_revision
        .checked_add(1)
        .ok_or_else(ErrorBody::invalid_payload)?;
    let preference = input
        .preference_id
        .as_deref()
        .map(crate::task_memory::id)
        .transpose()?
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let tx = db.transaction().map_err(journal_error)?;
    let affected = if input.expected_revision == 0 {
        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM personal_preferences", [], |row| {
                row.get(0)
            })
            .map_err(journal_error)?;
        if count >= MAX_PREFERENCES as i64 {
            return Err(ErrorBody::new(
                "preferences_full",
                false,
                "Remove a preference before adding another.",
            ));
        }
        tx.execute(
            "INSERT INTO personal_preferences (preference_id, name, value, pinned) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(name) DO NOTHING",
            params![preference, input.name, input.value, input.pinned],
        )
    } else {
        tx.execute(
            "UPDATE personal_preferences SET value = ?2, pinned = ?3, revision = revision + 1
             WHERE preference_id = ?1 AND revision = ?4 AND name = ?5",
            params![
                preference,
                input.value,
                input.pinned,
                input.expected_revision,
                input.name,
            ],
        )
    }
    .map_err(journal_error)?;
    if affected == 0 {
        return Err(changed());
    }
    tx.commit().map_err(journal_error)?;
    Ok(
        json!({"preference_id": preference, "name": input.name, "revision": next, "pinned": input.pinned}),
    )
}

pub(crate) fn remove(db: &Connection, preference: &str, revision: i64) -> Result<Value, ErrorBody> {
    let preference = crate::task_memory::id(preference)?;
    if revision <= 0 {
        return Err(ErrorBody::invalid_payload());
    }
    let affected = db
        .execute(
            "DELETE FROM personal_preferences WHERE preference_id = ?1 AND revision = ?2",
            params![preference, revision],
        )
        .map_err(journal_error)?;
    if affected == 0 {
        return Err(changed());
    }
    Ok(json!({"preference_id": preference, "removed": true}))
}
