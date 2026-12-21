//! Local channels, memberships and workspace bindings.
//!
//! Channel switches and bindings persist in journal schema 1. Binding requests
//! must carry an absolute directory. Context resolution selects the deepest
//! unique canonical root and never falls back from a stopped or disabled
//! nested binding.

use crate::domain::ErrorBody;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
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
            "SELECT EXISTS(SELECT 1 FROM channels WHERE name = ?1)",
            params![channel],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if exists {
        return Err(channel_exists());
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
    }))
}

pub fn set_channel_state(
    connection: &Connection,
    channel: &str,
    desired: &str,
) -> Result<Value, ErrorBody> {
    if !valid_name(channel) {
        return Err(invalid_name());
    }
    let updated = connection
        .execute(
            "UPDATE channels
             SET desired_state = ?1, observed_state = ?1,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE name = ?2",
            params![desired, channel],
        )
        .map_err(|_| journal_error())?;
    if updated == 0 {
        return Err(unknown_channel());
    }
    let row = connection
        .query_row(
            "SELECT channel_id, generation, name, desired_state
             FROM channels WHERE name = ?1",
            params![channel],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .map_err(|_| journal_error())?;
    Ok(json!({
        "channel_id": row.0,
        "channel": row.2,
        "generation": row.1,
        "desired": row.3,
    }))
}

pub fn bind_path(
    connection: &mut Connection,
    path: &str,
    channel: &str,
    agent: &str,
) -> Result<Value, ErrorBody> {
    if !valid_name(channel) || !valid_name(agent) {
        return Err(invalid_name());
    }
    let canonical = canonical_dir(path)?;
    let root = canonical.to_str().ok_or_else(invalid_path)?.to_owned();

    let transaction = connection.transaction().map_err(|_| journal_error())?;
    let channel_row = transaction
        .query_row(
            "SELECT channel_id, generation, desired_state
             FROM channels WHERE name = ?1",
            params![channel],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|_| journal_error())?
        .ok_or_else(unknown_channel)?;
    let (channel_id, generation, desired) = channel_row;

    let existing_agent: Option<String> = transaction
        .query_row(
            "SELECT agent_id FROM memberships
             WHERE channel_id = ?1 AND display_name = ?2",
            params![&channel_id, agent],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let agent_id = if let Some(agent_id) = existing_agent {
        agent_id
    } else {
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
                "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
                 VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
                params![&channel_id, &agent_id, agent],
            )
            .map_err(|_| journal_error())?;
        agent_id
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
    transaction.commit().map_err(|_| journal_error())?;

    Ok(json!({
        "binding_id": binding_id.clone(),
        "binding": binding_id,
        "channel_id": channel_id,
        "channel": channel,
        "generation": generation,
        "agent_id": agent_id,
        "agent": agent,
        "root": root,
        "desired": desired,
    }))
}

pub struct Context {
    pub channel_id: String,
    pub channel: String,
    pub generation: i64,
    pub agent_id: String,
    pub agent: String,
    pub binding: String,
    pub desired: String,
    pub root: String,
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
        })
    }
}

pub fn resolve_context(connection: &Connection, cwd: &str) -> Result<Context, ErrorBody> {
    let canonical = canonical_dir(cwd)?;
    let mut statement = connection
        .prepare(
            "SELECT b.binding_id, b.canonical_root, b.enabled,
                    c.channel_id, c.name, c.generation, c.desired_state,
                    b.agent_id, m.display_name
             FROM bindings b
             JOIN channels c ON c.channel_id = b.channel_id
             JOIN memberships m ON m.channel_id = b.channel_id
                               AND m.agent_id = b.agent_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
            ))
        })
        .map_err(|_| journal_error())?;

    let mut deepest = 0;
    let mut candidates = Vec::new();
    for row in rows {
        let row = row.map_err(|_| journal_error())?;
        let root = Path::new(&row.1);
        if canonical.starts_with(root) {
            let depth = root.components().count();
            if depth > deepest {
                deepest = depth;
                candidates.clear();
                candidates.push(row);
            } else if depth == deepest {
                candidates.push(row);
            }
        }
    }

    if candidates.is_empty() {
        return Err(missing_context());
    }
    if candidates.len() > 1 {
        return Err(ambiguous_binding());
    }
    let binding = candidates.remove(0);
    if !binding.2 {
        return Err(binding_disabled());
    }
    if binding.6 != "running" {
        return Err(channel_stopped());
    }
    Ok(Context {
        channel_id: binding.3,
        channel: binding.4,
        generation: binding.5,
        agent_id: binding.7,
        agent: binding.8,
        binding: binding.0,
        desired: binding.6,
        root: binding.1,
    })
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
    name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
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

fn invalid_path() -> ErrorBody {
    ErrorBody::new(
        "invalid_path",
        false,
        "The workspace path must be an accessible absolute directory.",
    )
}

fn missing_context() -> ErrorBody {
    ErrorBody::new(
        "missing_context",
        false,
        "No binding matches the current directory.",
    )
}

fn ambiguous_binding() -> ErrorBody {
    ErrorBody::new(
        "ambiguous_binding",
        false,
        "More than one binding matches the deepest root.",
    )
}

fn binding_disabled() -> ErrorBody {
    ErrorBody::new(
        "binding_disabled",
        false,
        "The deepest matching binding is disabled.",
    )
}

fn channel_stopped() -> ErrorBody {
    ErrorBody::new(
        "channel_stopped",
        false,
        "The deepest matching channel is stopped.",
    )
}
