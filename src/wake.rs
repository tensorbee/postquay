//! Local notification and opt-in host wake receipts (F-051).
//!
//! Six stages are recorded independently per addressed item and binding:
//! `received`, `notified`, `wake requested`, `session started`, `claimed` and
//! `handled`. A local notification is the default: the durable `notified_at`
//! record plus the terminal view. Host wake is opt-in per binding and runs one
//! fixed operator-configured program through a dedicated supervisor thread.
//!
//! Nothing here carries message content. A launcher is spawned with
//! `std::process::Command` (no shell), fixed program and arguments, null
//! standard streams, `cwd` at the binding's canonical root and the daemon's
//! environment unchanged. It is killed with its process group (Unix) or
//! `Child::kill` (Windows) after `max_runtime_seconds`.
//!
//! A wake stage never blocks delivery: every stage write ignores its own error,
//! so a failed record cannot roll back a committed message or an ingest page
//! (S9-R6). The service thread remains the only journal writer; the supervisor
//! never opens the journal and reports over an `mpsc` channel.

use crate::domain::ErrorBody;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// The five host labels F-050 introduced; a wake host must be one of them.
pub const HOSTS: &[&str] = &["codex", "claude-code", "antigravity", "opencode", "omp"];

pub const DEFAULT_COALESCE_SECONDS: i64 = 60;
pub const DEFAULT_RATE_LIMIT_PER_HOUR: i64 = 6;
pub const DEFAULT_MAX_RUNTIME_SECONDS: i64 = 300;
pub const COALESCE_MIN_SECONDS: i64 = 10;
pub const COALESCE_MAX_SECONDS: i64 = 3600;
pub const RATE_LIMIT_MIN: i64 = 1;
pub const RATE_LIMIT_MAX: i64 = 60;
pub const MAX_RUNTIME_MIN_SECONDS: i64 = 5;
pub const MAX_RUNTIME_MAX_SECONDS: i64 = 3600;
pub const RATE_WINDOW_SECONDS: i64 = 3600;
/// Keep the newest records per binding and drop anything older than this.
pub const RECORDS_PER_BINDING: i64 = 500;
pub const RECORD_RETENTION_DAYS: i64 = 30;
/// The failure log returned by `wake status` and the terminal view.
pub const MAX_FAILURES: usize = 10;
/// The supervisor's bounded launch queue.
pub const LAUNCH_QUEUE: usize = 4;
/// How often the supervisor polls running children.
const SUPERVISOR_POLL: Duration = Duration::from_millis(50);
/// For a launcher that was told to end, before it is killed.
const TIME_TO_END: Duration = Duration::from_secs(2);

pub const OUTCOME_LAUNCHED: &str = "launched";
pub const OUTCOME_FAILED: &str = "failed";
pub const OUTCOME_TIMEOUT: &str = "timeout";
pub const OUTCOME_RATE_LIMITED: &str = "rate_limited";
pub const OUTCOME_CANCELLED: &str = "cancelled";
pub const OUTCOME_UNSUPPORTED_HOST: &str = "unsupported_host";

pub const CLASS_LAUNCH_FAILED: &str = "launch_failed";
pub const CLASS_TIMEOUT: &str = "timeout";
pub const CLASS_RATE_LIMITED: &str = "rate_limited";
pub const CLASS_UNSUPPORTED_HOST: &str = "unsupported_host";
pub const CLASS_BINDING_DISABLED: &str = "binding_disabled";
pub const CLASS_CHANNEL_STOPPED: &str = "channel_stopped";
pub const CLASS_SESSION_REVOKED: &str = "session_revoked";
pub const CLASS_MEMBERSHIP_REVOKED: &str = "membership_revoked";
pub const CLASS_GRANT_REVOKED: &str = "grant_revoked";
pub const CLASS_PROFILE_LOGGED_OUT: &str = "profile_logged_out";

fn journal_error() -> ErrorBody {
    ErrorBody::new("journal_error", false, "The journal operation failed.")
}

fn now_sql() -> &'static str {
    "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')"
}

/// One per-binding wake configuration. A binding without a settings row keeps
/// the local-notification default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub binding_id: String,
    pub channel_id: String,
    pub agent_id: String,
    pub enabled: bool,
    pub host: Option<String>,
    pub launcher_program: Option<String>,
    pub launcher_args: Vec<String>,
    pub coalesce_seconds: i64,
    pub rate_limit_per_hour: i64,
    pub max_runtime_seconds: i64,
    pub verified_at: Option<String>,
    pub last_wake_at: Option<String>,
}

/// The per-binding block `wake status`, `wake configure` and the terminal view
/// return. IDs, integers, state words and timestamps only.
pub fn status_block(connection: &Connection, binding_id: &str) -> Result<Value, ErrorBody> {
    let binding: Option<(String, String, String)> = connection
        .query_row(
            "SELECT binding_id, channel_id, agent_id FROM bindings WHERE binding_id = ?1",
            params![binding_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let Some((binding_id, channel_id, agent_id)) = binding else {
        return Err(ErrorBody::unknown_binding());
    };
    let settings = read_settings(connection, &binding_id)?;
    let (received, notified, requested, started, claimed, handled): (i64, i64, i64, i64, i64, i64) =
        connection
            .query_row(
                "SELECT COUNT(*),
                        COALESCE(SUM(notified_at IS NOT NULL), 0),
                        COALESCE(SUM(wake_requested_at IS NOT NULL), 0),
                        COALESCE(SUM(session_started_at IS NOT NULL), 0),
                        COALESCE(SUM(claimed_at IS NOT NULL), 0),
                        COALESCE(SUM(handled_at IS NOT NULL), 0)
                 FROM wake_records WHERE binding_id = ?1",
                params![&binding_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .map_err(|_| journal_error())?;
    let awaiting_session: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM wake_records
             WHERE binding_id = ?1 AND wake_requested_at IS NOT NULL
               AND session_started_at IS NULL
               AND (wake_outcome IS NULL OR wake_outcome = 'launched'))",
            params![&binding_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let mut statement = connection
        .prepare(
            "SELECT message_id, failure_class, COALESCE(wake_requested_at, updated_at)
             FROM wake_records
             WHERE binding_id = ?1 AND failure_class IS NOT NULL
             ORDER BY updated_at DESC, message_id DESC LIMIT ?2",
        )
        .map_err(|_| journal_error())?;
    let failures = statement
        .query_map(params![&binding_id, MAX_FAILURES as i64], |row| {
            Ok(json!({
                "message_id": row.get::<_, String>(0)?,
                "failure_class": row.get::<_, String>(1)?,
                "at": row.get::<_, String>(2)?,
            }))
        })
        .map_err(|_| journal_error())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())?;
    drop(statement);

    let (configured, enabled, host, coalesce, rate_limit, max_runtime, verified_at, last_wake_at) =
        match &settings {
            Some(settings) => (
                true,
                settings.enabled,
                settings.host.clone(),
                settings.coalesce_seconds,
                settings.rate_limit_per_hour,
                settings.max_runtime_seconds,
                settings.verified_at.clone(),
                settings.last_wake_at.clone(),
            ),
            None => (
                false,
                false,
                None,
                DEFAULT_COALESCE_SECONDS,
                DEFAULT_RATE_LIMIT_PER_HOUR,
                DEFAULT_MAX_RUNTIME_SECONDS,
                None,
                None,
            ),
        };
    let mode = if enabled && host.is_some() {
        "host"
    } else {
        "local"
    };
    Ok(json!({
        "binding_id": binding_id,
        "channel_id": channel_id,
        "agent_id": agent_id,
        "host": host,
        "mode": mode,
        "enabled": enabled,
        "configured": configured,
        "verified": verified_at.is_some(),
        "coalesce_seconds": coalesce,
        "rate_limit_per_hour": rate_limit,
        "max_runtime_seconds": max_runtime,
        "last_wake_at": last_wake_at,
        "awaiting_session": awaiting_session,
        "counts": {
            "received": received,
            "notified": notified,
            "wake_requested": requested,
            "session_started": started,
            "claimed": claimed,
            "handled": handled,
        },
        "failures": failures,
    }))
}

fn read_settings(connection: &Connection, binding_id: &str) -> Result<Option<Settings>, ErrorBody> {
    #[allow(clippy::type_complexity)] // One row of the settings table.
    let row: Option<(
        String,
        String,
        String,
        i64,
        Option<String>,
        Option<String>,
        String,
        i64,
        i64,
        i64,
        Option<String>,
        Option<String>,
    )> = connection
        .query_row(
            "SELECT binding_id, channel_id, agent_id, enabled, host, launcher_program,
                    launcher_args_json, coalesce_seconds, rate_limit_per_hour,
                    max_runtime_seconds, verified_at, last_wake_at
             FROM wake_settings WHERE binding_id = ?1",
            params![binding_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                ))
            },
        )
        .optional()
        .map_err(|_| journal_error())?;
    let Some(row) = row else {
        return Ok(None);
    };
    let args: Vec<String> = serde_json::from_str(&row.6).unwrap_or_default();
    Ok(Some(Settings {
        binding_id: row.0,
        channel_id: row.1,
        agent_id: row.2,
        enabled: row.3 != 0,
        host: row.4,
        launcher_program: row.5,
        launcher_args: args,
        coalesce_seconds: row.7,
        rate_limit_per_hour: row.8,
        max_runtime_seconds: row.9,
        verified_at: row.10,
        last_wake_at: row.11,
    }))
}

/// `wake status`: every binding, optionally narrowed by immutable IDs.
pub fn status_value(
    connection: &Connection,
    binding_id: Option<&str>,
    channel_id: Option<&str>,
    profile_id: Option<&str>,
) -> Result<Value, ErrorBody> {
    if let Some(binding_id) = binding_id {
        return Ok(json!({"bindings": [status_block(connection, binding_id)?]}));
    }
    let mut statement = connection
        .prepare(
            "SELECT b.binding_id FROM bindings b
             JOIN channels c ON c.channel_id = b.channel_id
             WHERE (?1 IS NULL OR b.channel_id = ?1)
               AND (?2 IS NULL OR c.profile_id = ?2)
             ORDER BY b.channel_id, b.agent_id, b.binding_id",
        )
        .map_err(|_| journal_error())?;
    let ids = statement
        .query_map(params![channel_id, profile_id], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|_| journal_error())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())?;
    drop(statement);
    let mut bindings = Vec::with_capacity(ids.len());
    for id in ids {
        bindings.push(status_block(connection, &id)?);
    }
    Ok(json!({"bindings": bindings}))
}

/// The `context.features.wake` block.
pub fn feature_value(connection: &Connection, binding_id: &str) -> Value {
    match read_settings(connection, binding_id) {
        Ok(Some(settings)) => {
            let mode = if settings.enabled && settings.host.is_some() {
                "host"
            } else {
                "local"
            };
            json!({
                "enabled": settings.enabled,
                "verified": settings.verified_at.is_some(),
                "host": settings.host,
                "mode": mode,
            })
        }
        _ => json!({
            "enabled": false,
            "verified": false,
            "host": Value::Null,
            "mode": "local",
        }),
    }
}

/// The bounded per-channel wake block carried by the operator snapshot.
#[cfg(test)]
pub fn channel_summary(connection: &Connection, channel_id: &str) -> Value {
    let mut statement = match connection.prepare(
        "SELECT binding_id FROM bindings WHERE channel_id = ?1
         ORDER BY agent_id, binding_id LIMIT 11",
    ) {
        Ok(statement) => statement,
        Err(_) => return json!({"bindings": [], "truncated": false}),
    };
    let ids = match statement
        .query_map(params![channel_id], |row| row.get::<_, String>(0))
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
    {
        Ok(ids) => ids,
        Err(_) => return json!({"bindings": [], "truncated": false}),
    };
    drop(statement);
    channel_summary_for_bindings(connection, &ids)
}

/// Build the bounded per-channel wake block from pre-loaded binding IDs
/// ordered by `(agent_id, binding_id)` so `snapshot::snapshot` never rescans
/// `bindings` per channel (SC38-002 / ARCH38-001).
pub fn channel_summary_for_bindings(connection: &Connection, ids: &[String]) -> Value {
    let truncated = ids.len() > 10;
    let bindings: Vec<Value> = ids
        .iter()
        .take(10)
        .filter_map(|id| status_block(connection, id).ok())
        .collect();
    json!({"bindings": bindings, "truncated": truncated})
}

/// One `wake configure` request, already parsed by the CLI.
#[derive(Clone, Debug)]
pub struct ConfigureRequest<'a> {
    pub binding_id: &'a str,
    pub enable: bool,
    pub disable: bool,
    pub host: Option<&'a str>,
    pub launcher: Option<&'a str>,
    pub launcher_args: &'a [String],
    pub coalesce_seconds: Option<i64>,
    pub rate_limit_per_hour: Option<i64>,
    pub max_runtime_seconds: Option<i64>,
    pub confirmed: bool,
}

/// Enable, update or disable one binding's host automation. `--disable` cancels
/// every pending wake in the same short transaction.
pub fn configure(
    connection: &Connection,
    request: &ConfigureRequest<'_>,
) -> Result<Value, ErrorBody> {
    let binding: Option<(String, String)> = connection
        .query_row(
            "SELECT binding_id, channel_id FROM bindings WHERE binding_id = ?1",
            params![request.binding_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let Some((binding_id, channel_id)) = binding else {
        return Err(ErrorBody::unknown_binding());
    };
    let agent_id: String = connection
        .query_row(
            "SELECT agent_id FROM bindings WHERE binding_id = ?1",
            params![&binding_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;

    if request.enable && request.disable {
        return Err(ErrorBody::invalid_request());
    }
    if request.disable {
        connection
            .execute(
                &format!(
                    "UPDATE wake_settings SET enabled = 0, updated_at = {}
                     WHERE binding_id = ?1",
                    now_sql()
                ),
                params![&binding_id],
            )
            .map_err(|_| journal_error())?;
        cancel_binding(connection, &binding_id, CLASS_BINDING_DISABLED)?;
        return status_block(connection, &binding_id);
    }
    if !request.enable {
        return Err(ErrorBody::invalid_request());
    }

    let host = request.host.ok_or_else(ErrorBody::invalid_request)?;
    if !HOSTS.contains(&host) {
        return Err(ErrorBody::new(
            "unsupported_host",
            false,
            format!("Unknown host. Use one of these: {}.", HOSTS.join(", ")),
        ));
    }
    let launcher = request.launcher.ok_or_else(ErrorBody::invalid_request)?;
    let path = Path::new(launcher);
    if !path.is_absolute() || !path.is_file() {
        return Err(ErrorBody::invalid_request());
    }
    let coalesce = request.coalesce_seconds.unwrap_or(DEFAULT_COALESCE_SECONDS);
    if !(COALESCE_MIN_SECONDS..=COALESCE_MAX_SECONDS).contains(&coalesce) {
        return Err(ErrorBody::invalid_request());
    }
    let rate_limit = request
        .rate_limit_per_hour
        .unwrap_or(DEFAULT_RATE_LIMIT_PER_HOUR);
    if !(RATE_LIMIT_MIN..=RATE_LIMIT_MAX).contains(&rate_limit) {
        return Err(ErrorBody::invalid_request());
    }
    let max_runtime = request
        .max_runtime_seconds
        .unwrap_or(DEFAULT_MAX_RUNTIME_SECONDS);
    if !(MAX_RUNTIME_MIN_SECONDS..=MAX_RUNTIME_MAX_SECONDS).contains(&max_runtime) {
        return Err(ErrorBody::invalid_request());
    }
    if request.launcher_args.iter().any(|arg| arg.contains('\0')) {
        return Err(ErrorBody::invalid_request());
    }
    let args_json =
        serde_json::to_string(request.launcher_args).map_err(|_| ErrorBody::invalid_request())?;
    if !(2..=4096).contains(&args_json.len()) {
        return Err(ErrorBody::invalid_request());
    }
    if !request.confirmed {
        // The operator sees the exact launcher and the binding's canonical
        // root before confirming. This response writes nothing.
        let root: String = connection
            .query_row(
                "SELECT canonical_root FROM bindings WHERE binding_id = ?1",
                params![&binding_id],
                |row| row.get(0),
            )
            .map_err(|_| journal_error())?;
        let mut error = ErrorBody::new(
            "confirmation_required",
            false,
            "This change needs a terminal confirmation or --yes.",
        );
        error.details = Some(json!({
            "binding_id": binding_id,
            "host": host,
            "launcher": launcher,
            "launcher_args": request.launcher_args,
            "cwd": root,
        }));
        return Err(error);
    }

    let existing = read_settings(connection, &binding_id)?;
    let previous_host = existing.as_ref().and_then(|settings| settings.host.clone());
    let previous_program = existing
        .as_ref()
        .and_then(|settings| settings.launcher_program.clone());
    let previous_args = existing
        .as_ref()
        .map(|settings| settings.launcher_args.clone())
        .unwrap_or_default();
    // Verification is per binding and host. Any change to the host or the
    // fixed launcher invalidates an earlier end-to-end proof.
    let changed = previous_host.as_deref() != Some(host)
        || previous_program.as_deref() != Some(launcher)
        || previous_args != request.launcher_args;
    connection
        .execute(
            &format!(
                "INSERT INTO wake_settings
                 (binding_id, channel_id, agent_id, enabled, host, launcher_program,
                  launcher_args_json, coalesce_seconds, rate_limit_per_hour,
                  max_runtime_seconds, verified_at, last_wake_at, updated_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL, {})
                 ON CONFLICT(binding_id) DO UPDATE SET
                     channel_id = excluded.channel_id,
                     agent_id = excluded.agent_id,
                     enabled = 1,
                     host = excluded.host,
                     launcher_program = excluded.launcher_program,
                     launcher_args_json = excluded.launcher_args_json,
                     coalesce_seconds = excluded.coalesce_seconds,
                     rate_limit_per_hour = excluded.rate_limit_per_hour,
                     max_runtime_seconds = excluded.max_runtime_seconds,
                     verified_at = CASE WHEN ?10 THEN NULL ELSE wake_settings.verified_at END,
                     updated_at = excluded.updated_at",
                now_sql()
            ),
            params![
                &binding_id,
                &channel_id,
                &agent_id,
                host,
                launcher,
                args_json,
                coalesce,
                rate_limit,
                max_runtime,
                changed,
            ],
        )
        .map_err(|_| journal_error())?;
    status_block(connection, &binding_id)
}

/// Cancel every pending wake of one binding in one short transaction. A record
/// with a started session is no longer pending and keeps its stage.
pub fn cancel_binding(
    connection: &Connection,
    binding_id: &str,
    class: &str,
) -> Result<usize, ErrorBody> {
    connection
        .execute(
            &format!(
                "UPDATE wake_records
                 SET wake_outcome = '{OUTCOME_CANCELLED}', failure_class = ?2, updated_at = {}
                 WHERE binding_id = ?1 AND wake_requested_at IS NOT NULL
                   AND session_started_at IS NULL
                   AND (wake_outcome IS NULL OR wake_outcome IN ('launched', 'timeout'))",
                now_sql()
            ),
            params![binding_id, class],
        )
        .map_err(|_| journal_error())
}

pub fn cancel_channel(
    connection: &Connection,
    channel_id: &str,
    class: &str,
) -> Result<usize, ErrorBody> {
    connection
        .execute(
            &format!(
                "UPDATE wake_records
                 SET wake_outcome = '{OUTCOME_CANCELLED}', failure_class = ?2, updated_at = {}
                 WHERE channel_id = ?1 AND wake_requested_at IS NOT NULL
                   AND session_started_at IS NULL
                   AND (wake_outcome IS NULL OR wake_outcome IN ('launched', 'timeout'))",
                now_sql()
            ),
            params![channel_id, class],
        )
        .map_err(|_| journal_error())
}

/// Cancel every pending wake of one profile's channels, for a revoked device
/// grant observed on reconnect or an operator logout.
pub fn cancel_profile(
    connection: &Connection,
    profile_id: &str,
    class: &str,
) -> Result<usize, ErrorBody> {
    connection
        .execute(
            &format!(
                "UPDATE wake_records
                 SET wake_outcome = '{OUTCOME_CANCELLED}', failure_class = ?2, updated_at = {}
                 WHERE wake_requested_at IS NOT NULL
                   AND session_started_at IS NULL
                   AND (wake_outcome IS NULL OR wake_outcome IN ('launched', 'timeout'))
                   AND channel_id IN (SELECT channel_id FROM channels WHERE profile_id = ?1)",
                now_sql()
            ),
            params![profile_id, class],
        )
        .map_err(|_| journal_error())
}

/// The bindings of a channel, whose launchers a cancellation stops, also those
/// whose agent has already begun. Read them before a detach or purge deletes
/// them.
pub fn bindings_of_channel(connection: &Connection, channel_id: &str) -> Vec<String> {
    binding_ids(
        connection,
        "SELECT binding_id FROM bindings WHERE channel_id = ?1",
        channel_id,
    )
}

/// Cancel every pending wake of one departing/reassigned agent in one channel
/// and return its binding IDs so callers can stop any running launchers
/// (SC38-003).
pub fn cancel_agent(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    class: &str,
) -> Vec<String> {
    let bindings = bindings_of_agent(connection, channel_id, agent_id);
    for binding_id in &bindings {
        let _ = cancel_binding(connection, binding_id, class);
    }
    bindings
}

/// The bindings of one departing agent in one channel.
pub fn bindings_of_agent(connection: &Connection, channel_id: &str, agent_id: &str) -> Vec<String> {
    connection
        .prepare("SELECT binding_id FROM bindings WHERE channel_id = ?1 AND agent_id = ?2")
        .and_then(|mut statement| {
            statement
                .query_map(params![channel_id, agent_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_default()
}

/// The bindings of every channel of a profile.
pub fn bindings_of_profile(connection: &Connection, profile_id: &str) -> Vec<String> {
    binding_ids(
        connection,
        "SELECT binding_id FROM bindings
         WHERE channel_id IN (SELECT channel_id FROM channels WHERE profile_id = ?1)",
        profile_id,
    )
}

fn binding_ids(connection: &Connection, query: &str, id: &str) -> Vec<String> {
    connection
        .prepare(query)
        .and_then(|mut statement| {
            statement
                .query_map(params![id], |row| row.get::<_, String>(0))
                .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        })
        .unwrap_or_default()
}

/// Record `received` (and, when the channel is running and the service is not
/// paused, `notified`) for one addressed item, one row per binding of the
/// recipient agent. Errors are ignored: a stage never rolls back delivery.
pub fn record_delivery(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    recipient_agent_id: Option<&str>,
    notified: bool,
) {
    let Some(recipient) = recipient_agent_id else {
        return;
    };
    let bindings: Vec<String> = match connection
        .prepare("SELECT binding_id FROM bindings WHERE channel_id = ?1 AND agent_id = ?2")
        .and_then(|mut statement| {
            statement
                .query_map(params![channel_id, recipient], |row| row.get(0))
                .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        }) {
        Ok(bindings) => bindings,
        Err(_) => return,
    };
    let notified_expr = if notified { now_sql() } else { "NULL" };
    for binding_id in bindings {
        let _ = connection.execute(
            &format!(
                "INSERT OR IGNORE INTO wake_records
                 (channel_id, message_id, agent_id, binding_id, received_at,
                  notified_at, coalesced, updated_at)
                 VALUES (?1, ?2, ?3, ?4, {}, {}, 0, {})",
                now_sql(),
                notified_expr,
                now_sql()
            ),
            params![channel_id, message_id, recipient, binding_id],
        );
    }
}

/// Record `handled` for every addressed item in one thread that belongs to the
/// replying agent. Called inside the committing transaction of an `ack`,
/// `answer`, `clarification` or `resolution`.
pub fn record_handled(connection: &Connection, channel_id: &str, thread_id: &str, agent_id: &str) {
    let _ = connection.execute(
        &format!(
            "UPDATE wake_records SET handled_at = {}, updated_at = {}
             WHERE channel_id = ?1 AND agent_id = ?2 AND handled_at IS NULL
               AND message_id IN (SELECT message_id FROM messages
                                  WHERE channel_id = ?1 AND thread_id = ?3
                                    AND recipient_agent_id = ?2)",
            now_sql(),
            now_sql()
        ),
        params![channel_id, agent_id, thread_id],
    );
}

/// Record `claimed` for one message and binding. A claim report that arrives
/// after the channel stopped is a cancellation, never a stage. A claim verifies
/// the binding only inside the wake's causal window: the wake was `launched`,
/// the claiming session was issued at or after `wake_requested_at`, and the
/// claim landed within `max_runtime_seconds`. A claim made by hand after a
/// failed, timed-out, cancelled or long-past wake writes the stage and nothing
/// else (S9-R3).
pub fn record_claimed(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    binding_id: &str,
    issued_at_millis: u64,
) {
    match channel_running(connection, channel_id) {
        Ok(true) => {}
        Ok(false) => {
            let _ = cancel_binding(connection, binding_id, CLASS_CHANNEL_STOPPED);
            return;
        }
        Err(_) => return,
    }
    let _ = connection.execute(
        &format!(
            "UPDATE wake_records SET claimed_at = {}, updated_at = {}
             WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3
               AND claimed_at IS NULL",
            now_sql(),
            now_sql()
        ),
        params![channel_id, message_id, binding_id],
    );
    let _ = connection.execute(
        &format!(
            "UPDATE wake_settings SET verified_at = COALESCE(verified_at, {}), updated_at = {}
             WHERE binding_id = ?1 AND verified_at IS NULL
               AND EXISTS(SELECT 1 FROM wake_records
                          WHERE binding_id = ?1 AND message_id = ?2
                            AND claimed_at IS NOT NULL
                            AND wake_requested_at IS NOT NULL
                            AND wake_outcome = 'launched'
                            AND (CAST(strftime('%s', wake_requested_at) AS INTEGER) * 1000
                                 + CAST(substr(strftime('%f', wake_requested_at), 4) AS INTEGER))
                                <= ?3
                            AND CAST(strftime('%s', claimed_at) AS INTEGER)
                              - CAST(strftime('%s', wake_requested_at) AS INTEGER)
                              <= wake_settings.max_runtime_seconds)",
            now_sql(),
            now_sql()
        ),
        params![binding_id, message_id, issued_at_millis as i64],
    );
}

/// Record `session started` from a real `authorize_session`. Only a session
/// issued at or after a record's `wake_requested_at` can mark it, so a session
/// that was already running before the wake never marks or verifies a later
/// wake. A session issued after the wake but outside the runtime window still
/// marks the record but never verifies the binding (S9-R3).
pub fn record_session_started(connection: &Connection, binding_id: &str, issued_at_millis: u64) {
    let _ = connection.execute(
        &format!(
            "UPDATE wake_records SET session_started_at = {}, updated_at = {}
             WHERE binding_id = ?1 AND wake_requested_at IS NOT NULL
               AND session_started_at IS NULL
               AND (CAST(strftime('%s', wake_requested_at) AS INTEGER) * 1000
                    + CAST(substr(strftime('%f', wake_requested_at), 4) AS INTEGER)) <= ?2
               AND (wake_outcome IS NULL OR wake_outcome IN ('launched', 'timeout'))",
            now_sql(),
            now_sql()
        ),
        params![binding_id, issued_at_millis as i64],
    );
    let _ = connection.execute(
        &format!(
            "UPDATE wake_settings SET verified_at = COALESCE(verified_at, {}), updated_at = {}
             WHERE binding_id = ?1 AND verified_at IS NULL
               AND EXISTS(SELECT 1 FROM wake_records r
                          WHERE r.binding_id = ?1
                            AND r.wake_requested_at IS NOT NULL
                            AND r.session_started_at IS NOT NULL
                            AND r.wake_outcome = 'launched'
                            AND (CAST(strftime('%s', r.wake_requested_at) AS INTEGER) * 1000
                                 + CAST(substr(strftime('%f', r.wake_requested_at), 4) AS INTEGER))
                                <= ?2
                            AND CAST(strftime('%s', r.session_started_at) AS INTEGER)
                              - CAST(strftime('%s', r.wake_requested_at) AS INTEGER)
                              <= wake_settings.max_runtime_seconds)",
            now_sql(),
            now_sql()
        ),
        params![binding_id, issued_at_millis as i64],
    );
}

/// One supervisor report. The supervisor never opens the journal; the service
/// thread applies these in a short transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeReport {
    /// The fixed launcher started. The wake is now `launched`.
    Started {
        binding_id: String,
        channel_id: String,
        message_id: String,
    },
    /// The child exited (`launched`), was killed at `max_runtime` (`timeout`),
    /// or could not be started or ended with an error (`failed`).
    Finished {
        binding_id: String,
        channel_id: String,
        message_id: String,
        outcome: &'static str,
    },
}

fn session_started(connection: &Connection, report: &WakeReport) -> bool {
    let (WakeReport::Started {
        binding_id,
        channel_id,
        message_id,
    }
    | WakeReport::Finished {
        binding_id,
        channel_id,
        message_id,
        ..
    }) = report;
    connection
        .query_row(
            "SELECT session_started_at IS NOT NULL FROM wake_records
             WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3",
            params![channel_id, message_id, binding_id],
            |row| row.get(0),
        )
        .unwrap_or(false)
}

pub fn apply_report(connection: &Connection, report: &WakeReport) {
    // A report that arrives after a cancellation must never turn `cancelled`
    // back into `launched`, `timeout` or `failed` (S9 pass-2 finding 1).
    match report {
        WakeReport::Started {
            binding_id,
            channel_id,
            message_id,
        } => {
            let changed = connection
                .execute(
                    &format!(
                        "UPDATE wake_records SET wake_outcome = 'launched', failure_class = NULL,
                                updated_at = {}
                         WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3
                           AND (wake_outcome IS NULL OR wake_outcome <> 'cancelled')",
                        now_sql()
                    ),
                    params![channel_id, message_id, binding_id],
                )
                .unwrap_or(0);
            if changed > 0 {
                let _ = connection.execute(
                    &format!(
                        "UPDATE wake_settings SET last_wake_at = {}, updated_at = {}
                         WHERE binding_id = ?1",
                        now_sql(),
                        now_sql()
                    ),
                    params![binding_id],
                );
            }
        }
        WakeReport::Finished {
            binding_id,
            channel_id,
            message_id,
            outcome,
        } => {
            let (state, class) = match *outcome {
                OUTCOME_TIMEOUT => (OUTCOME_TIMEOUT, Some(CLASS_TIMEOUT)),
                // An agent that read its messages was launched, however it ended.
                OUTCOME_FAILED if !session_started(connection, report) => {
                    (OUTCOME_FAILED, Some(CLASS_LAUNCH_FAILED))
                }
                _ => (OUTCOME_LAUNCHED, None),
            };
            let _ = connection.execute(
                &format!(
                    "UPDATE wake_records SET wake_outcome = ?4, failure_class = ?5,
                            updated_at = {}
                     WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3
                       AND (wake_outcome IS NULL OR wake_outcome <> 'cancelled')",
                    now_sql()
                ),
                params![channel_id, message_id, binding_id, state, class],
            );
        }
    }
}

/// One fixed launcher request handed to the supervisor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchRequest {
    pub binding_id: String,
    pub channel_id: String,
    pub message_id: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub max_runtime: Duration,
}

/// The dedicated supervisor thread. It owns spawns, never opens the journal and
/// reports over a bounded `mpsc` channel. A cancellation control message kills
/// the matching children with `kill_tree` and waits on them, and sends no report
/// that could overwrite `cancelled` (S9 pass-2 finding 1).
pub struct WakeSupervisor {
    requests: Option<SyncSender<(u64, LaunchRequest)>>,
    cancellations: Option<mpsc::Sender<(u64, Vec<String>)>>,
    reports: Receiver<WakeReport>,
    sequence: AtomicU64,
    shared: Shared,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// What the supervisor has in hand, by binding.
#[derive(Default)]
struct InHand {
    /// How many launches were handed over and have not started.
    waiting: HashMap<String, usize>,
    running: HashSet<String>,
}

type Shared = Arc<Mutex<InHand>>;

fn lock(shared: &Shared) -> std::sync::MutexGuard<'_, InHand> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn no_longer_waits(shared: &Shared, binding_id: &str) {
    let waiting = &mut lock(shared).waiting;
    if let Some(count) = waiting.get_mut(binding_id) {
        *count -= 1;
        if *count == 0 {
            waiting.remove(binding_id);
        }
    }
}

impl WakeSupervisor {
    pub fn start() -> Self {
        let (requests, incoming) = mpsc::sync_channel::<(u64, LaunchRequest)>(LAUNCH_QUEUE);
        let (cancellations, controls) = mpsc::channel::<(u64, Vec<String>)>();
        let (reports_tx, reports) = mpsc::channel::<WakeReport>();
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let shared = Shared::default();
        let theirs = Arc::clone(&shared);
        let handle = thread::spawn(move || supervise(incoming, controls, reports_tx, theirs, flag));
        Self {
            requests: Some(requests),
            cancellations: Some(cancellations),
            reports,
            sequence: AtomicU64::new(0),
            shared,
            shutdown,
            handle: Some(handle),
        }
    }

    /// Submit one launch. A full queue or a stopped supervisor is a refusal; the
    /// caller records `failed` with `launch_failed` and never retries.
    pub fn submit(&self, request: LaunchRequest) -> bool {
        let Some(sender) = self.requests.as_ref() else {
            return false;
        };
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst);
        let binding_id = request.binding_id.clone();
        *lock(&self.shared)
            .waiting
            .entry(binding_id.clone())
            .or_default() += 1;
        match sender.try_send((sequence, request)) {
            Ok(()) => {
                self.wake_thread();
                true
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                no_longer_waits(&self.shared, &binding_id);
                false
            }
        }
    }

    /// Whether a launch of this binding has still to start. What it starts
    /// reads every message that is there by then.
    fn waits(&self, binding_id: &str) -> bool {
        lock(&self.shared).waiting.contains_key(binding_id)
    }

    /// Every binding with a program that runs or is about to.
    fn busy(&self) -> Vec<String> {
        let in_hand = lock(&self.shared);
        let waiting = in_hand.waiting.keys();
        in_hand.running.iter().chain(waiting).cloned().collect()
    }

    /// Stop what works for a channel that no longer runs. There are many ways to
    /// stop, archive or lose a channel, here and on another computer, so this
    /// looks at the result instead of waiting to be told.
    pub fn stop_closed(&self, connection: &Connection) {
        let mut closed = Vec::new();
        for binding_id in self.busy() {
            let channel = connection
                .query_row(
                    "SELECT b.channel_id,
                            c.desired_state = 'running' AND c.observed_state NOT IN
                                ('membership_revoked', 'archived', 'purged', 'detached'),
                            b.enabled,
                            COALESCE(m.origin <> 'remote_peer', 0)
                     FROM bindings b
                     JOIN channels c ON c.channel_id = b.channel_id
                     LEFT JOIN memberships m
                       ON m.channel_id = b.channel_id AND m.agent_id = b.agent_id
                     WHERE b.binding_id = ?1",
                    params![binding_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, bool>(1)?,
                            row.get::<_, bool>(2)?,
                            row.get::<_, bool>(3)?,
                        ))
                    },
                )
                .optional();
            match channel {
                Ok(Some((_, true, true, true))) | Err(_) => continue,
                Ok(Some((channel_id, false, _, _))) => {
                    let _ = cancel_channel(connection, &channel_id, CLASS_CHANNEL_STOPPED);
                }
                // The folder now belongs to another channel.
                Ok(Some((_, true, false, _))) => {
                    let _ = cancel_binding(connection, &binding_id, CLASS_BINDING_DISABLED);
                }
                // The agent departed or was reassigned to another account (SC38-003).
                Ok(Some((_, true, true, false))) => {
                    let _ = cancel_binding(connection, &binding_id, CLASS_MEMBERSHIP_REVOKED);
                }
                Ok(None) => {}
            }
            closed.push(binding_id);
        }
        self.cancel(&closed);
    }

    /// Kill every running child of these bindings and discard launches that were
    /// submitted before this control message. The journal cancellation must be
    /// written first; a later report for the same record is ignored.
    pub fn cancel(&self, binding_ids: &[String]) {
        if binding_ids.is_empty() {
            return;
        }
        let Some(sender) = self.cancellations.as_ref() else {
            return;
        };
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst);
        let _ = sender.send((sequence, binding_ids.to_vec()));
        self.wake_thread();
    }

    fn wake_thread(&self) {
        if let Some(handle) = self.handle.as_ref() {
            handle.thread().unpark();
        }
    }

    pub fn try_report(&self) -> Option<WakeReport> {
        self.reports.try_recv().ok()
    }

    /// Stop the supervisor and kill every child it still owns. Tests and the
    /// daemon both call this, so no launched child outlives the daemon.
    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.requests = None;
        self.cancellations = None;
        self.wake_thread();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WakeSupervisor {
    fn drop(&mut self) {
        self.stop();
    }
}

struct RunningChild {
    child: Child,
    sequence: u64,
    binding_id: String,
    channel_id: String,
    message_id: String,
    cwd: PathBuf,
    started: Instant,
    max_runtime: Duration,
    /// The launcher ended and was reported, but it left programs behind. They
    /// are stopped at the same limit and by the same events as the launcher.
    ended: bool,
    /// Since when it has been told to end.
    stopping: Option<Instant>,
}

impl RunningChild {
    /// Ask first: `session launch` then closes the session it opened.
    fn end(&mut self) {
        if self.stopping.is_none() {
            ask_to_end(&mut self.child);
            self.stopping = Some(Instant::now());
        }
    }

    /// Whether one that was told to end is gone. When its time is up, it is
    /// killed.
    fn is_over(&mut self) -> bool {
        let ended = !matches!(self.child.try_wait(), Ok(None));
        if ended && !group_exists(&self.child) {
            return true;
        }
        let late = self
            .stopping
            .is_none_or(|since| since.elapsed() >= TIME_TO_END);
        if late {
            kill_tree(&mut self.child);
            let _ = self.child.wait();
        }
        late
    }
}

fn supervise(
    incoming: Receiver<(u64, LaunchRequest)>,
    controls: Receiver<(u64, Vec<String>)>,
    reports: mpsc::Sender<WakeReport>,
    shared: Shared,
    shutdown: Arc<AtomicBool>,
) {
    let mut running: Vec<RunningChild> = Vec::new();
    let mut pending: Vec<(u64, LaunchRequest)> = Vec::new();
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        // A cancellation is applied before any new spawn, so a launch already
        // handed over is killed rather than left to `max_runtime`.
        let mut cancellations: Vec<(u64, Vec<String>)> = Vec::new();
        while let Ok(control) = controls.try_recv() {
            cancellations.push(control);
        }
        while let Ok(request) = incoming.try_recv() {
            pending.push(request);
        }
        // Controls and launches use separate channels, so the sequence number
        // is the total order: only work submitted before the cancellation is
        // dropped, and a later legitimate wake is still spawned.
        for (sequence, binding_ids) in cancellations {
            let cancelled: HashSet<&str> = binding_ids.iter().map(String::as_str).collect();
            for entry in &mut running {
                if entry.sequence < sequence && cancelled.contains(entry.binding_id.as_str()) {
                    entry.end();
                }
            }
            pending.retain(|(submitted, request)| {
                let dropped =
                    *submitted < sequence && cancelled.contains(request.binding_id.as_str());
                if dropped {
                    no_longer_waits(&shared, &request.binding_id);
                }
                !dropped
            });
        }
        for (sequence, request) in std::mem::take(&mut pending) {
            // Two agents must not work in one folder at the same time, whichever
            // channels woke them.
            if running
                .iter()
                .any(|entry| entry.binding_id == request.binding_id || entry.cwd == request.cwd)
            {
                pending.push((sequence, request));
                continue;
            }
            no_longer_waits(&shared, &request.binding_id);
            match spawn(&request) {
                Ok(child) => {
                    let _ = reports.send(WakeReport::Started {
                        binding_id: request.binding_id.clone(),
                        channel_id: request.channel_id.clone(),
                        message_id: request.message_id.clone(),
                    });
                    running.push(RunningChild {
                        child,
                        sequence,
                        binding_id: request.binding_id,
                        channel_id: request.channel_id,
                        message_id: request.message_id,
                        cwd: request.cwd,
                        started: Instant::now(),
                        max_runtime: request.max_runtime,
                        ended: false,
                        stopping: None,
                    });
                }
                Err(_) => {
                    let _ = reports.send(WakeReport::Finished {
                        binding_id: request.binding_id,
                        channel_id: request.channel_id,
                        message_id: request.message_id,
                        outcome: OUTCOME_FAILED,
                    });
                }
            }
        }
        let mut index = 0;
        while index < running.len() {
            let entry = &mut running[index];
            if entry.stopping.is_some() {
                if entry.is_over() {
                    running.remove(index);
                } else {
                    index += 1;
                }
                continue;
            }
            if entry.ended {
                if !group_exists(&entry.child) {
                    running.remove(index);
                } else {
                    if entry.started.elapsed() >= entry.max_runtime {
                        entry.end();
                    }
                    index += 1;
                }
                continue;
            }
            match entry.child.try_wait() {
                Ok(Some(status)) => {
                    let _ = reports.send(WakeReport::Finished {
                        binding_id: entry.binding_id.clone(),
                        channel_id: entry.channel_id.clone(),
                        message_id: entry.message_id.clone(),
                        outcome: if status.success() {
                            OUTCOME_LAUNCHED
                        } else {
                            OUTCOME_FAILED
                        },
                    });
                    entry.ended = true;
                }
                Ok(None) => {
                    if entry.started.elapsed() >= entry.max_runtime {
                        entry.end();
                        let _ = reports.send(WakeReport::Finished {
                            binding_id: entry.binding_id.clone(),
                            channel_id: entry.channel_id.clone(),
                            message_id: entry.message_id.clone(),
                            outcome: OUTCOME_TIMEOUT,
                        });
                    }
                    index += 1;
                }
                Err(_) => {
                    kill_tree(&mut entry.child);
                    let _ = entry.child.wait();
                    let _ = reports.send(WakeReport::Finished {
                        binding_id: entry.binding_id.clone(),
                        channel_id: entry.channel_id.clone(),
                        message_id: entry.message_id.clone(),
                        outcome: OUTCOME_FAILED,
                    });
                    running.remove(index);
                }
            }
        }
        let now: HashSet<String> = running.iter().map(|e| e.binding_id.clone()).collect();
        let mut in_hand = lock(&shared);
        if in_hand.running != now {
            in_hand.running = now;
        }
        drop(in_hand);
        // Children can only be polled. Without any, sleep until the next launch,
        // cancellation or stop: each of them unparks this thread, and one that
        // came after the queues were read makes `park` return at once.
        if running.is_empty() && pending.is_empty() {
            thread::park();
        } else {
            thread::park_timeout(SUPERVISOR_POLL);
        }
    }
    for entry in &mut running {
        entry.end();
    }
    while !running.is_empty() {
        running.retain_mut(|entry| !entry.is_over());
        thread::sleep(SUPERVISOR_POLL);
    }
}

fn spawn(request: &LaunchRequest) -> std::io::Result<Child> {
    let mut command = Command::new(&request.program);
    command
        .args(&request.args)
        .current_dir(&request.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // One process group per wake so a launcher's children are killed with
        // it at the maximum runtime (S9-R5).
        command
            .process_group(0)
            .env(crate::session::WAKE_PROCESS_GROUP, "1");
    }
    command.spawn()
}

/// Whether a program of this wake still runs after its launcher ended. No other
/// process gets the number of a group that has members, and a group is asked for
/// every few milliseconds, long before a number comes round again.
#[cfg(unix)]
fn group_exists(child: &Child) -> bool {
    unsafe { libc::kill(-(child.id() as libc::pid_t), 0) == 0 }
}

#[cfg(windows)]
fn group_exists(_: &Child) -> bool {
    false
}

#[cfg(unix)]
fn ask_to_end(child: &mut Child) {
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGTERM);
    }
}

#[cfg(windows)]
fn ask_to_end(child: &mut Child) {
    kill_tree(child);
}

#[cfg(unix)]
fn kill_tree(child: &mut Child) {
    let pid = child.id() as libc::pid_t;
    // The child was spawned as its own process group leader, so a negative pid
    // reaches the whole group.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.kill();
}

#[cfg(windows)]
fn kill_tree(child: &mut Child) {
    let _ = child.kill();
}

/// True when the channel is running and its membership is not revoked.
pub fn channel_running(connection: &Connection, channel_id: &str) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT desired_state = 'running'
                AND observed_state NOT IN
                    ('membership_revoked', 'archived', 'purged', 'detached',
                     'logged_out', 'signed_out', 'reauth_required', 'locked')
             FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())
        .map(|value| value.unwrap_or(false))
}

fn profile_allows(connection: &Connection, channel_id: &str) -> bool {
    let state: Option<Option<String>> = connection
        .query_row(
            "SELECT p.observed_state FROM channels c
             LEFT JOIN profiles p ON p.profile_id = c.profile_id
             WHERE c.channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    match state {
        Some(Some(state)) => !matches!(
            state.as_str(),
            "reauth_required" | "logged_out" | "signed_out" | "locked"
        ),
        _ => true,
    }
}

fn binding_enabled(connection: &Connection, binding_id: &str) -> bool {
    connection
        .query_row(
            "SELECT enabled FROM bindings WHERE binding_id = ?1",
            params![binding_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .is_some_and(|enabled| enabled != 0)
}

struct PendingWake {
    channel_id: String,
    message_id: String,
    wake_requested_at: String,
}

fn pending_wake(connection: &Connection, binding_id: &str) -> Option<PendingWake> {
    connection
        .query_row(
            "SELECT channel_id, message_id, wake_requested_at FROM wake_records
             WHERE binding_id = ?1 AND wake_requested_at IS NOT NULL
               AND session_started_at IS NULL
               AND (wake_outcome IS NULL OR wake_outcome = 'launched')
             ORDER BY wake_requested_at DESC, message_id DESC LIMIT 1",
            params![binding_id],
            |row| {
                Ok(PendingWake {
                    channel_id: row.get(0)?,
                    message_id: row.get(1)?,
                    wake_requested_at: row.get(2)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten()
}

fn within_coalesce(connection: &Connection, wake_requested_at: &str, coalesce: i64) -> bool {
    connection
        .query_row(
            "SELECT (CAST(strftime('%s', 'now') AS INTEGER)
                   - CAST(strftime('%s', ?1) AS INTEGER)) < ?2",
            params![wake_requested_at, coalesce],
            |row| row.get::<_, i64>(0),
        )
        .map(|inside| inside != 0)
        .unwrap_or(false)
}

fn recent_wakes(connection: &Connection, binding_id: &str) -> i64 {
    connection
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM wake_records
                 WHERE binding_id = ?1 AND wake_requested_at IS NOT NULL
                   AND CAST(strftime('%s', 'now') AS INTEGER)
                     - CAST(strftime('%s', wake_requested_at) AS INTEGER)
                     < {RATE_WINDOW_SECONDS}
                   AND (wake_outcome IS NULL OR wake_outcome != 'cancelled')"
            ),
            params![binding_id],
            |row| row.get(0),
        )
        .unwrap_or(0)
}

/// Request at most one host wake per binding for one addressed item. The gates
/// run before the spawn: enabled settings, a known host, an absolute launcher,
/// a running channel, an allowed profile, an active binding, coalescing and the
/// hourly rate limit.
pub fn request_wake(
    connection: &Connection,
    supervisor: &WakeSupervisor,
    channel_id: &str,
    message_id: &str,
    recipient_agent_id: &str,
    paused: bool,
) {
    if paused || !channel_running(connection, channel_id).unwrap_or(false) {
        return;
    }
    if !profile_allows(connection, channel_id) {
        return;
    }
    let bindings: Vec<String> = match connection
        .prepare(
            "SELECT ws.binding_id FROM wake_settings ws
             JOIN bindings b ON b.binding_id = ws.binding_id
             WHERE ws.channel_id = ?1 AND ws.agent_id = ?2 AND ws.enabled = 1
               AND b.enabled = 1",
        )
        .and_then(|mut statement| {
            statement
                .query_map(params![channel_id, recipient_agent_id], |row| row.get(0))
                .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        }) {
        Ok(bindings) => bindings,
        Err(_) => return,
    };
    for binding_id in bindings {
        let _ = request_one(connection, supervisor, &binding_id, channel_id, message_id);
    }
}

fn request_one(
    connection: &Connection,
    supervisor: &WakeSupervisor,
    binding_id: &str,
    channel_id: &str,
    message_id: &str,
) -> Result<(), ErrorBody> {
    let Some(settings) = read_settings(connection, binding_id)? else {
        return Ok(());
    };
    if !settings.enabled {
        return Ok(());
    }
    let Some(host) = settings.host.as_deref() else {
        return Ok(());
    };
    if !HOSTS.contains(&host) {
        mark_outcome(
            connection,
            channel_id,
            message_id,
            binding_id,
            OUTCOME_UNSUPPORTED_HOST,
            Some(CLASS_UNSUPPORTED_HOST),
        )?;
        return Ok(());
    }
    let Some(program) = settings.launcher_program.as_deref() else {
        return Ok(());
    };
    let program_path = Path::new(program);
    if !program_path.is_absolute() || !program_path.is_file() {
        mark_outcome(
            connection,
            channel_id,
            message_id,
            binding_id,
            OUTCOME_FAILED,
            Some(CLASS_LAUNCH_FAILED),
        )?;
        return Ok(());
    }
    if !binding_enabled(connection, binding_id) {
        return Ok(());
    }
    // One message starts an agent once.
    let had_its_launch: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM wake_records
                           WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3
                             AND wake_requested_at IS NOT NULL)",
            params![channel_id, message_id, binding_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if had_its_launch {
        return Ok(());
    }

    // An agent that has yet to read its inbox finds this message there. One that
    // has read it may not look again, so another launch follows it.
    let pending = pending_wake(connection, binding_id);
    if supervisor.waits(binding_id)
        || pending.as_ref().is_some_and(|pending| {
            within_coalesce(
                connection,
                &pending.wake_requested_at,
                settings.coalesce_seconds,
            )
        })
    {
        if let Some(pending) = pending {
            let _ = connection.execute(
                &format!(
                    "UPDATE wake_records SET coalesced = coalesced + 1, updated_at = {}
                     WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3",
                    now_sql()
                ),
                params![pending.channel_id, pending.message_id, binding_id],
            );
        }
        return Ok(());
    }

    if recent_wakes(connection, binding_id) >= settings.rate_limit_per_hour {
        mark_outcome(
            connection,
            channel_id,
            message_id,
            binding_id,
            OUTCOME_RATE_LIMITED,
            Some(CLASS_RATE_LIMITED),
        )?;
        return Ok(());
    }

    let root: String = connection
        .query_row(
            "SELECT canonical_root FROM bindings WHERE binding_id = ?1",
            params![binding_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let request = LaunchRequest {
        binding_id: binding_id.to_owned(),
        channel_id: channel_id.to_owned(),
        message_id: message_id.to_owned(),
        program: program_path.to_path_buf(),
        args: settings.launcher_args.clone(),
        cwd: PathBuf::from(root),
        max_runtime: Duration::from_secs(settings.max_runtime_seconds.max(1) as u64),
    };
    if !supervisor.submit(request) {
        mark_outcome(
            connection,
            channel_id,
            message_id,
            binding_id,
            OUTCOME_FAILED,
            Some(CLASS_LAUNCH_FAILED),
        )?;
        return Ok(());
    }
    // `wake_requested_at` is written only after the launch was submitted, so a
    // recorded request always means one fixed program was handed over.
    let _ = connection.execute(
        &format!(
            "UPDATE wake_records SET wake_requested_at = {}, updated_at = {}
             WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3
               AND wake_requested_at IS NULL",
            now_sql(),
            now_sql()
        ),
        params![channel_id, message_id, binding_id],
    );
    Ok(())
}

fn mark_outcome(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    binding_id: &str,
    outcome: &str,
    class: Option<&str>,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            &format!(
                "UPDATE wake_records SET wake_outcome = ?4, failure_class = ?5,
                        updated_at = {}
                 WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3",
                now_sql()
            ),
            params![channel_id, message_id, binding_id, outcome, class],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Keep the newest 500 records per binding and drop anything older than 30
/// days. Run at start and hourly; it is bounded and content-free.
pub fn sweep(connection: &Connection) -> Result<usize, ErrorBody> {
    let removed = connection
        .execute(
            &format!(
                "DELETE FROM wake_records WHERE updated_at < strftime('%Y-%m-%dT%H:%M:%fZ',
                    'now', '-{RECORD_RETENTION_DAYS} days')"
            ),
            [],
        )
        .map_err(|_| journal_error())?;
    let trimmed = connection
        .execute(
            &format!(
                "DELETE FROM wake_records WHERE rowid IN (
                    SELECT rowid FROM (
                        SELECT rowid, ROW_NUMBER() OVER (
                            PARTITION BY binding_id
                            ORDER BY received_at DESC, message_id DESC
                        ) AS rank FROM wake_records
                    ) WHERE rank > {RECORDS_PER_BINDING}
                )"
            ),
            [],
        )
        .map_err(|_| journal_error())?;
    Ok(removed + trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;
    use uuid::Uuid;

    const CHANNEL: &str = "00000000-0000-4000-8000-0000000000c1";
    const AGENT: &str = "00000000-0000-4000-8000-0000000000a1";
    const BINDING: &str = "00000000-0000-4000-8000-0000000000b1";
    const MESSAGE: &str = "00000000-0000-4000-8000-0000000000e1";

    fn epoch_millis() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    fn journal() -> Journal {
        let journal = Journal::open_in_memory().expect("journal");
        let connection = journal.connection();
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES (?1, 1, 'cleanroom', 'running', 'running', 0, ?2, ?2)",
                params![CHANNEL, "2026-01-01T00:00:00Z"],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'infra', ?2)",
                params![AGENT, "2026-01-01T00:00:00Z"],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO memberships
                 (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
                 VALUES (?1, ?2, 'infra', ?3, 1, 'local')",
                params![CHANNEL, AGENT, "2026-01-01T00:00:00Z"],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO bindings
                 (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
                 VALUES (?1, ?2, ?3, '/synthetic', 1, ?4)",
                params![BINDING, CHANNEL, AGENT, "2026-01-01T00:00:00Z"],
            )
            .unwrap();
        journal
    }

    #[test]
    fn a_binding_without_settings_reports_the_local_default() {
        let journal = journal();
        let block = status_block(journal.connection(), BINDING).unwrap();
        assert_eq!(block["configured"].as_bool(), Some(false));
        assert_eq!(block["enabled"].as_bool(), Some(false));
        assert_eq!(block["mode"].as_str(), Some("local"));
        assert_eq!(block["host"], Value::Null);
        assert_eq!(block["counts"]["received"].as_i64(), Some(0));
        assert_eq!(block["awaiting_session"].as_bool(), Some(false));
        assert_eq!(
            status_block(journal.connection(), &Uuid::new_v4().to_string())
                .unwrap_err()
                .code,
            "unknown_binding"
        );
    }

    #[test]
    fn delivery_writes_received_and_notified_per_binding() {
        let journal = journal();
        let connection = journal.connection();
        record_delivery(connection, CHANNEL, MESSAGE, Some(AGENT), true);
        record_delivery(connection, CHANNEL, MESSAGE, Some(AGENT), true);
        let block = status_block(connection, BINDING).unwrap();
        assert_eq!(block["counts"]["received"].as_i64(), Some(1));
        assert_eq!(block["counts"]["notified"].as_i64(), Some(1));
        let (received, notified): (String, Option<String>) = connection
            .query_row(
                "SELECT received_at, notified_at FROM wake_records
                 WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3",
                params![CHANNEL, MESSAGE, BINDING],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(!received.is_empty());
        assert!(notified.is_some());
        // A standalone status has no recipient and creates no record.
        record_delivery(connection, CHANNEL, MESSAGE, None, true);
        assert_eq!(
            status_block(connection, BINDING).unwrap()["counts"]["received"].as_i64(),
            Some(1)
        );
    }

    #[test]
    fn a_paused_delivery_records_received_but_not_notified() {
        let journal = journal();
        let connection = journal.connection();
        record_delivery(connection, CHANNEL, MESSAGE, Some(AGENT), false);
        let block = status_block(connection, BINDING).unwrap();
        assert_eq!(block["counts"]["received"].as_i64(), Some(1));
        assert_eq!(block["counts"]["notified"].as_i64(), Some(0));
    }

    #[test]
    fn configure_validates_host_launcher_and_bounds() {
        let mut journal = journal();
        let script = std::env::temp_dir().join(format!("pq-wake-launcher-{}", Uuid::new_v4()));
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        let connection = journal.connection_mut();
        let base = ConfigureRequest {
            binding_id: BINDING,
            enable: true,
            disable: false,
            host: Some("codex"),
            launcher: script.to_str(),
            launcher_args: &[],
            coalesce_seconds: None,
            rate_limit_per_hour: None,
            max_runtime_seconds: None,
            confirmed: true,
        };
        let block = configure(connection, &base).unwrap();
        assert_eq!(block["configured"].as_bool(), Some(true));
        assert_eq!(block["enabled"].as_bool(), Some(true));
        assert_eq!(block["mode"].as_str(), Some("host"));
        assert_eq!(block["verified"].as_bool(), Some(false));

        let unknown_host = ConfigureRequest {
            host: Some("vim"),
            ..base.clone()
        };
        let refused = configure(connection, &unknown_host).unwrap_err();
        assert_eq!(refused.code, "unsupported_host");
        assert!(
            refused.description.ends_with("opencode, omp."),
            "no `all` here"
        );
        let relative = ConfigureRequest {
            launcher: Some("script.sh"),
            ..base.clone()
        };
        assert_eq!(
            configure(connection, &relative).unwrap_err().code,
            "invalid_request"
        );
        let missing = ConfigureRequest {
            launcher: Some("/nonexistent/pq-launcher"),
            ..base.clone()
        };
        assert_eq!(
            configure(connection, &missing).unwrap_err().code,
            "invalid_request"
        );
        let out_of_bounds = ConfigureRequest {
            max_runtime_seconds: Some(1),
            ..base.clone()
        };
        assert_eq!(
            configure(connection, &out_of_bounds).unwrap_err().code,
            "invalid_request"
        );
        let unconfirmed = ConfigureRequest {
            confirmed: false,
            ..base.clone()
        };
        let error = configure(connection, &unconfirmed).unwrap_err();
        assert_eq!(error.code, "confirmation_required");
        assert_eq!(
            error.details.as_ref().unwrap()["cwd"].as_str(),
            Some("/synthetic")
        );

        let disabled = ConfigureRequest {
            enable: false,
            disable: true,
            host: None,
            launcher: None,
            launcher_args: &[],
            ..base.clone()
        };
        let block = configure(connection, &disabled).unwrap();
        assert_eq!(block["enabled"].as_bool(), Some(false));
        assert_eq!(block["mode"].as_str(), Some("local"));
        assert_eq!(block["configured"].as_bool(), Some(true));
        let _ = std::fs::remove_file(&script);
    }

    #[test]
    fn a_session_outside_the_wake_window_never_verifies() {
        let journal = journal();
        let connection = journal.connection();
        connection
            .execute(
                "INSERT INTO wake_settings
                 (binding_id, channel_id, agent_id, enabled, host, launcher_program,
                  launcher_args_json, coalesce_seconds, rate_limit_per_hour,
                  max_runtime_seconds, updated_at)
                 VALUES (?1, ?2, ?3, 1, 'codex', '/synthetic/launcher', '[]', 60, 6, 5, ?4)",
                params![BINDING, CHANNEL, AGENT, "2026-01-01T00:00:00Z"],
            )
            .unwrap();
        // A wake launched long ago, then a manual session long after it.
        connection
            .execute(
                "INSERT INTO wake_records
                 (channel_id, message_id, agent_id, binding_id, received_at,
                  wake_requested_at, wake_outcome, updated_at)
                 VALUES (?1, ?2, ?3, ?4, '2026-01-01T00:00:00.000Z',
                         '2026-01-01T00:00:00.000Z', 'launched', '2026-01-01T00:00:00.000Z')",
                params![CHANNEL, MESSAGE, AGENT, BINDING],
            )
            .unwrap();
        record_session_started(connection, BINDING, epoch_millis());
        let block = status_block(connection, BINDING).unwrap();
        assert_eq!(block["counts"]["session_started"].as_i64(), Some(1));
        assert_eq!(
            block["verified"].as_bool(),
            Some(false),
            "a session outside the causal window never verifies"
        );

        // A real wake inside the window verifies.
        let message = Uuid::new_v4().to_string();
        connection
            .execute(
                &format!(
                    "INSERT INTO wake_records
                     (channel_id, message_id, agent_id, binding_id, received_at,
                      wake_requested_at, wake_outcome, updated_at)
                     VALUES (?1, ?2, ?3, ?4, {}, {}, 'launched', {})",
                    now_sql(),
                    now_sql(),
                    now_sql()
                ),
                params![CHANNEL, message, AGENT, BINDING],
            )
            .unwrap();
        record_session_started(connection, BINDING, epoch_millis());
        assert_eq!(
            status_block(connection, BINDING).unwrap()["verified"].as_bool(),
            Some(true)
        );
    }

    #[test]
    fn a_session_issued_before_the_wake_never_marks_or_verifies_it() {
        let journal = journal();
        let connection = journal.connection();
        connection
            .execute(
                "INSERT INTO wake_settings
                 (binding_id, channel_id, agent_id, enabled, host, launcher_program,
                  launcher_args_json, coalesce_seconds, rate_limit_per_hour,
                  max_runtime_seconds, updated_at)
                 VALUES (?1, ?2, ?3, 1, 'codex', '/synthetic/launcher', '[]', 60, 6, 300, ?4)",
                params![BINDING, CHANNEL, AGENT, "2026-01-01T00:00:00Z"],
            )
            .unwrap();
        connection
            .execute(
                &format!(
                    "INSERT INTO wake_records
                     (channel_id, message_id, agent_id, binding_id, received_at,
                      wake_requested_at, wake_outcome, updated_at)
                     VALUES (?1, ?2, ?3, ?4, {}, {}, 'launched', {})",
                    now_sql(),
                    now_sql(),
                    now_sql()
                ),
                params![CHANNEL, MESSAGE, AGENT, BINDING],
            )
            .unwrap();
        // The manual session was approved before the wake was requested, so it
        // can neither mark the record nor verify the binding (S9-R3).
        record_session_started(connection, BINDING, epoch_millis().saturating_sub(60_000));
        let block = status_block(connection, BINDING).unwrap();
        assert_eq!(block["counts"]["session_started"].as_i64(), Some(0));
        assert_eq!(block["verified"].as_bool(), Some(false));
        assert_eq!(block["awaiting_session"].as_bool(), Some(true));

        // A session issued at or after the request is the real wake-to-session
        // chain and verifies it.
        record_session_started(connection, BINDING, epoch_millis());
        let block = status_block(connection, BINDING).unwrap();
        assert_eq!(block["counts"]["session_started"].as_i64(), Some(1));
        assert_eq!(block["verified"].as_bool(), Some(true));
        assert_eq!(block["awaiting_session"].as_bool(), Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn one_message_starts_an_agent_once() {
        let folder = tempfile::tempdir().expect("folder");
        let journal = journal();
        let connection = journal.connection();
        let root = folder.path().to_str().expect("path");
        connection
            .execute("UPDATE bindings SET canonical_root = ?1", [root])
            .unwrap();
        connection
            .execute(
                "INSERT INTO wake_settings
                 (binding_id, channel_id, agent_id, enabled, host, launcher_program,
                  launcher_args_json, coalesce_seconds, rate_limit_per_hour,
                  max_runtime_seconds, updated_at)
                 VALUES (?1, ?2, ?3, 1, 'codex', '/usr/bin/true', '[]', 10, 6, 60, ?4)",
                params![BINDING, CHANNEL, AGENT, "2026-01-01T00:00:00Z"],
            )
            .unwrap();
        let mut supervisor = WakeSupervisor::start();
        let mut started = 0;
        for _ in 0..3 {
            record_delivery(connection, CHANNEL, MESSAGE, Some(AGENT), true);
            request_wake(connection, &supervisor, CHANNEL, MESSAGE, AGENT, false);
            // The agent came and read its inbox.
            record_session_started(connection, BINDING, epoch_millis() + 1000);
            let deadline = Instant::now() + Duration::from_millis(700);
            while Instant::now() < deadline {
                if let Some(WakeReport::Started { .. }) = supervisor.try_report() {
                    started += 1;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        supervisor.stop();
        assert_eq!(started, 1);
    }

    #[test]
    fn handled_is_recorded_for_the_addressed_item_in_the_thread() {
        let journal = journal();
        let connection = journal.connection();
        let thread = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body,
                  created_at, actor_agent_name, actor_account_id, actor_username,
                  actor_device_id, actor_hostname, actor_session_id)
                 VALUES (?1, ?2, ?2, NULL, ?3, ?4, 'question', 1, '', '',
                         '2026-01-01T00:00:00Z', 'owner', 'local', 'local',
                         'device', 'unknown', 'session')",
                params![CHANNEL, thread, AGENT, AGENT],
            )
            .unwrap();
        record_delivery(connection, CHANNEL, &thread, Some(AGENT), true);
        record_handled(connection, CHANNEL, &thread, AGENT);
        assert_eq!(
            status_block(connection, BINDING).unwrap()["counts"]["handled"].as_i64(),
            Some(1)
        );
    }

    #[test]
    fn cancellation_only_touches_pending_records() {
        let journal = journal();
        let connection = journal.connection();
        for (message, started) in [(MESSAGE, false), (&Uuid::new_v4().to_string(), true)] {
            connection
                .execute(
                    &format!(
                        "INSERT INTO wake_records
                         (channel_id, message_id, agent_id, binding_id, received_at,
                          wake_requested_at, session_started_at, wake_outcome, updated_at)
                         VALUES (?1, ?2, ?3, ?4, {}, {}, {}, 'launched', {})",
                        now_sql(),
                        now_sql(),
                        if started { now_sql() } else { "NULL" },
                        now_sql()
                    ),
                    params![CHANNEL, message, AGENT, BINDING],
                )
                .unwrap();
        }
        assert_eq!(
            cancel_channel(connection, CHANNEL, CLASS_CHANNEL_STOPPED).unwrap(),
            1
        );
        let cancelled: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM wake_records
                 WHERE wake_outcome = 'cancelled' AND failure_class = 'channel_stopped'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cancelled, 1);
        let started: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM wake_records WHERE session_started_at IS NOT NULL
                   AND wake_outcome = 'launched'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(started, 1, "a started session is not pending");
    }

    #[test]
    fn cancel_profile_cancels_a_pending_wake_with_its_reason() {
        let journal = journal();
        let connection = journal.connection();
        let profile_id = "00000000-0000-4000-8000-0000000000f1";
        connection
            .execute(
                "INSERT INTO profiles
                 (profile_id, name, origin, account_id, device_id, desired_state,
                  observed_state, created_at, updated_at)
                 VALUES (?1, 'eng', 'https://example.test', 'account', 'device',
                         'signed_in', 'connected', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![profile_id],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE channels SET profile_id = ?1 WHERE channel_id = ?2",
                params![profile_id, CHANNEL],
            )
            .unwrap();
        for (message, started) in [(MESSAGE, false), (&Uuid::new_v4().to_string(), true)] {
            connection
                .execute(
                    &format!(
                        "INSERT INTO wake_records
                         (channel_id, message_id, agent_id, binding_id, received_at,
                          wake_requested_at, session_started_at, wake_outcome, updated_at)
                         VALUES (?1, ?2, ?3, ?4, {}, {}, {}, 'launched', {})",
                        now_sql(),
                        now_sql(),
                        if started { now_sql() } else { "NULL" },
                        now_sql()
                    ),
                    params![CHANNEL, message, AGENT, BINDING],
                )
                .unwrap();
        }
        assert_eq!(
            bindings_of_profile(connection, profile_id),
            vec![BINDING.to_owned()]
        );
        assert_eq!(
            cancel_profile(connection, profile_id, CLASS_GRANT_REVOKED).unwrap(),
            1
        );
        let cancelled: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM wake_records
                 WHERE wake_outcome = 'cancelled' AND failure_class = 'grant_revoked'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cancelled, 1, "only the pending record is cancelled");
        let started: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM wake_records WHERE session_started_at IS NOT NULL
                   AND wake_outcome = 'launched'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(started, 1, "a started session is not pending");
    }

    #[test]
    fn a_report_after_a_cancellation_never_overwrites_it() {
        let journal = journal();
        let connection = journal.connection();
        connection
            .execute(
                "INSERT INTO wake_records
                 (channel_id, message_id, agent_id, binding_id, received_at,
                  wake_requested_at, wake_outcome, failure_class, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'launched', NULL, ?5)",
                params![CHANNEL, MESSAGE, AGENT, BINDING, "2026-01-01T00:00:00Z"],
            )
            .unwrap();
        assert_eq!(
            cancel_binding(connection, BINDING, CLASS_CHANNEL_STOPPED).unwrap(),
            1
        );
        apply_report(
            connection,
            &WakeReport::Started {
                binding_id: BINDING.to_owned(),
                channel_id: CHANNEL.to_owned(),
                message_id: MESSAGE.to_owned(),
            },
        );
        apply_report(
            connection,
            &WakeReport::Finished {
                binding_id: BINDING.to_owned(),
                channel_id: CHANNEL.to_owned(),
                message_id: MESSAGE.to_owned(),
                outcome: OUTCOME_TIMEOUT,
            },
        );
        let (outcome, class): (String, Option<String>) = connection
            .query_row(
                "SELECT wake_outcome, failure_class FROM wake_records
                 WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3",
                params![CHANNEL, MESSAGE, BINDING],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(outcome, "cancelled");
        assert_eq!(class.as_deref(), Some("channel_stopped"));
    }

    #[test]
    fn a_claim_after_a_channel_stop_cancels_and_writes_no_stage() {
        let journal = journal();
        let connection = journal.connection();
        connection
            .execute(
                "INSERT INTO wake_records
                 (channel_id, message_id, agent_id, binding_id, received_at,
                  wake_requested_at, wake_outcome, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'launched', ?5)",
                params![CHANNEL, MESSAGE, AGENT, BINDING, "2026-01-01T00:00:00Z"],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE channels SET desired_state = 'stopped', observed_state = 'stopped'
                 WHERE channel_id = ?1",
                params![CHANNEL],
            )
            .unwrap();
        record_claimed(connection, CHANNEL, MESSAGE, BINDING, epoch_millis());
        let (claimed, outcome, class): (Option<String>, String, Option<String>) = connection
            .query_row(
                "SELECT claimed_at, wake_outcome, failure_class FROM wake_records
                 WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3",
                params![CHANNEL, MESSAGE, BINDING],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert!(claimed.is_none(), "no claim stage is written");
        assert_eq!(outcome, "cancelled");
        assert_eq!(class.as_deref(), Some("channel_stopped"));
    }

    #[test]
    fn a_claim_only_verifies_inside_the_wakes_causal_window() {
        let journal = journal();
        let connection = journal.connection();
        connection
            .execute(
                "INSERT INTO wake_settings
                 (binding_id, channel_id, agent_id, enabled, host, launcher_program,
                  launcher_args_json, coalesce_seconds, rate_limit_per_hour,
                  max_runtime_seconds, updated_at)
                 VALUES (?1, ?2, ?3, 1, 'codex', '/synthetic/launcher', '[]', 60, 6, 300, ?4)",
                params![BINDING, CHANNEL, AGENT, "2026-01-01T00:00:00Z"],
            )
            .unwrap();
        let seed = |message: &str, age: &str, outcome: &str| {
            connection
                .execute(
                    "INSERT INTO wake_records
                     (channel_id, message_id, agent_id, binding_id, received_at,
                      wake_requested_at, wake_outcome, updated_at)
                     VALUES (?1, ?2, ?3, ?4,
                             strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?5),
                             strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?5),
                             ?6, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
                    params![CHANNEL, message, AGENT, BINDING, age, outcome],
                )
                .unwrap();
        };
        let claimed = |message: &str| -> Option<String> {
            connection
                .query_row(
                    "SELECT claimed_at FROM wake_records
                     WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3",
                    params![CHANNEL, message, BINDING],
                    |row| row.get(0),
                )
                .unwrap()
        };

        // A failed and a timed-out wake write the claim stage but never verify.
        for (outcome, label) in [("failed", "failed"), ("timeout", "timed out")] {
            let message = Uuid::new_v4().to_string();
            seed(&message, "0 seconds", outcome);
            record_claimed(connection, CHANNEL, &message, BINDING, epoch_millis());
            assert!(
                claimed(&message).is_some(),
                "a claim after a {label} wake is still recorded"
            );
            assert_eq!(
                status_block(connection, BINDING).unwrap()["verified"].as_bool(),
                Some(false),
                "a claim after a {label} wake never verifies"
            );
        }

        // A claim outside the runtime window never verifies.
        let late = Uuid::new_v4().to_string();
        seed(&late, "-3600 seconds", "launched");
        record_claimed(connection, CHANNEL, &late, BINDING, epoch_millis());
        assert!(claimed(&late).is_some());
        assert_eq!(
            status_block(connection, BINDING).unwrap()["verified"].as_bool(),
            Some(false),
            "a claim an hour after the wake never verifies"
        );

        // A session that was already running before the wake cannot verify a
        // claim it makes later (finding 1).
        let stale_session = Uuid::new_v4().to_string();
        seed(&stale_session, "0 seconds", "launched");
        record_claimed(
            connection,
            CHANNEL,
            &stale_session,
            BINDING,
            epoch_millis().saturating_sub(60_000),
        );
        assert!(claimed(&stale_session).is_some());
        assert_eq!(
            status_block(connection, BINDING).unwrap()["verified"].as_bool(),
            Some(false),
            "a pre-existing session never verifies a later wake"
        );

        // Only a launched wake, a claim inside the window and a session issued
        // after the request verify the binding.
        let good = Uuid::new_v4().to_string();
        seed(&good, "0 seconds", "launched");
        record_claimed(connection, CHANNEL, &good, BINDING, epoch_millis());
        assert!(claimed(&good).is_some());
        assert_eq!(
            status_block(connection, BINDING).unwrap()["verified"].as_bool(),
            Some(true)
        );
    }

    #[test]
    fn the_sweep_keeps_the_newest_records_per_binding() {
        let journal = journal();
        let connection = journal.connection();
        for index in 0..(RECORDS_PER_BINDING + 5) {
            let message = format!("00000000-0000-4000-8000-{:012}", index);
            connection
                .execute(
                    "INSERT INTO wake_records
                     (channel_id, message_id, agent_id, binding_id, received_at,
                      coalesced, updated_at)
                     VALUES (?1, ?2, ?3, ?4,
                             strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?5), 0, ?6)",
                    params![
                        CHANNEL,
                        message,
                        AGENT,
                        BINDING,
                        format!("+{index} seconds"),
                        now_sql()
                    ],
                )
                .unwrap();
        }
        assert_eq!(sweep(connection).unwrap(), 5);
        let remaining: i64 = connection
            .query_row("SELECT COUNT(*) FROM wake_records", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, RECORDS_PER_BINDING);
    }

    #[test]
    fn the_supervisor_runs_a_fixed_launcher_and_reports() {
        let directory = std::env::temp_dir().join(format!("pq-wake-supervisor-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let log = directory.join("argv.log");
        let script = directory.join("launcher.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n{{ pwd; printf '%s\\n' \"$@\"; }} >> '{}'\nexit 0\n",
                log.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut supervisor = WakeSupervisor::start();
        assert!(supervisor.submit(LaunchRequest {
            binding_id: BINDING.to_owned(),
            channel_id: CHANNEL.to_owned(),
            message_id: MESSAGE.to_owned(),
            program: script.clone(),
            args: vec!["--fixed".to_owned(), "two words".to_owned()],
            cwd: directory.clone(),
            max_runtime: Duration::from_secs(5),
        }));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut started = false;
        let mut finished = false;
        while Instant::now() < deadline && !(started && finished) {
            if let Some(report) = supervisor.try_report() {
                match report {
                    WakeReport::Started { .. } => started = true,
                    WakeReport::Finished { outcome, .. } => {
                        assert_eq!(outcome, OUTCOME_LAUNCHED);
                        finished = true;
                    }
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
        supervisor.stop();
        assert!(started && finished);
        let text = std::fs::read_to_string(&log).unwrap();
        let mut lines = text.lines();
        // `pwd` prints the physical path; macOS temporary paths are symlinked.
        let physical = directory.canonicalize().unwrap();
        assert_eq!(lines.next(), physical.to_str());
        assert_eq!(lines.next(), Some("--fixed"));
        assert_eq!(lines.next(), Some("two words"));
        assert_eq!(lines.next(), None);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[cfg(unix)]
    #[test]
    fn a_launcher_that_ends_with_an_error_is_reported() {
        let mut supervisor = WakeSupervisor::start();
        assert!(supervisor.submit(LaunchRequest {
            binding_id: BINDING.to_owned(),
            channel_id: CHANNEL.to_owned(),
            message_id: MESSAGE.to_owned(),
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_owned(), "exit 3".to_owned()],
            cwd: std::env::temp_dir(),
            max_runtime: Duration::from_secs(5),
        }));
        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            assert!(Instant::now() < deadline, "no report");
            match supervisor.try_report() {
                Some(report @ WakeReport::Finished { .. }) => break report,
                _ => thread::sleep(Duration::from_millis(5)),
            }
        };
        supervisor.stop();

        let journal = journal();
        let connection = journal.connection();
        let outcome = |started: Option<&str>| -> (String, Option<String>) {
            connection
                .execute("DELETE FROM wake_records", [])
                .expect("clear");
            connection
                .execute(
                    "INSERT INTO wake_records (channel_id, message_id, agent_id, binding_id,
                         received_at, wake_requested_at, session_started_at, updated_at)
                     VALUES (?1, ?2, 'infra', ?3, '2026', '2026', ?4, '2026')",
                    params![CHANNEL, MESSAGE, BINDING, started],
                )
                .expect("record");
            apply_report(connection, &report);
            connection
                .query_row(
                    "SELECT wake_outcome, failure_class FROM wake_records",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("outcome")
        };
        let class = Some(CLASS_LAUNCH_FAILED.to_owned());
        assert_eq!(outcome(None), (OUTCOME_FAILED.to_owned(), class));
        // It read its messages, so it was there.
        assert_eq!(outcome(Some("2026")), (OUTCOME_LAUNCHED.to_owned(), None));
    }

    #[test]
    fn the_supervisor_kills_a_launcher_at_the_maximum_runtime() {
        let directory = std::env::temp_dir().join(format!("pq-wake-timeout-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let script = directory.join("launcher.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut supervisor = WakeSupervisor::start();
        assert!(supervisor.submit(LaunchRequest {
            binding_id: BINDING.to_owned(),
            channel_id: CHANNEL.to_owned(),
            message_id: MESSAGE.to_owned(),
            program: script,
            args: Vec::new(),
            cwd: directory.clone(),
            max_runtime: Duration::from_secs(1),
        }));
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut outcome = None;
        while Instant::now() < deadline {
            if let Some(WakeReport::Finished { outcome: value, .. }) = supervisor.try_report() {
                outcome = Some(value);
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        supervisor.stop();
        assert_eq!(outcome, Some(OUTCOME_TIMEOUT));
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// A launcher may start a program and end at once.
    #[cfg(unix)]
    #[test]
    fn what_a_launcher_leaves_behind_is_stopped_with_it() {
        use std::os::unix::fs::PermissionsExt;

        let directory = std::env::temp_dir().join(format!("pq-wake-left-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let script = directory.join("launcher.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 60 &\necho $! > \"$1\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Where nobody collects orphans, as in some containers, an ended process
        // keeps its number and is shown as `Z`.
        let alive = |pid: i32| {
            let shown = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .expect("ps");
            let state = String::from_utf8_lossy(&shown.stdout).trim().to_owned();
            !state.is_empty() && !state.starts_with('Z')
        };
        let gone = |pid: i32| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while alive(pid) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(25));
            }
            !alive(pid)
        };
        let mut supervisor = WakeSupervisor::start();
        for (name, seconds) in [("limit", 1), ("cancelled", 60), ("stopped", 60)] {
            let file = directory.join(name);
            assert!(supervisor.submit(LaunchRequest {
                binding_id: BINDING.to_owned(),
                channel_id: CHANNEL.to_owned(),
                message_id: MESSAGE.to_owned(),
                program: script.clone(),
                args: vec![file.to_str().unwrap().to_owned()],
                cwd: directory.clone(),
                max_runtime: Duration::from_secs(seconds),
            }));
            let deadline = Instant::now() + Duration::from_secs(10);
            let outcome = loop {
                assert!(Instant::now() < deadline, "{name}");
                if let Some(WakeReport::Finished { outcome, .. }) = supervisor.try_report() {
                    break outcome;
                }
                thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(outcome, OUTCOME_LAUNCHED);
            let pid = std::fs::read_to_string(&file).unwrap();
            let pid = pid.trim().parse().unwrap();
            assert!(name == "limit" || alive(pid), "{name}");
            match name {
                "cancelled" => supervisor.cancel(&[BINDING.to_owned()]),
                "stopped" => supervisor.stop(),
                _ => {}
            }
            assert!(gone(pid), "{name}");
        }
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// Archived on another computer, for example. Nobody tells the supervisor.
    #[cfg(unix)]
    #[test]
    fn a_channel_or_folder_that_ended_in_any_way_stops_its_programs() {
        for (change, class) in [
            (
                "UPDATE channels SET desired_state = 'stopped', observed_state = 'archived'",
                CLASS_CHANNEL_STOPPED,
            ),
            ("UPDATE bindings SET enabled = 0", CLASS_BINDING_DISABLED),
        ] {
            stops_its_programs(change, class);
        }
    }

    #[cfg(unix)]
    fn stops_its_programs(change: &str, class: &str) {
        let journal = journal();
        let connection = journal.connection();
        let directory = tempfile::tempdir().expect("folder");
        let supervisor = WakeSupervisor::start();
        let launch = |message: &str| {
            connection
                .execute(
                    "INSERT INTO wake_records
                     (channel_id, message_id, agent_id, binding_id, received_at,
                      wake_requested_at, wake_outcome, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'now', 'now', 'launched', 'now')",
                    params![CHANNEL, message, AGENT, BINDING],
                )
                .expect("record");
            assert!(supervisor.submit(LaunchRequest {
                binding_id: BINDING.to_owned(),
                channel_id: CHANNEL.to_owned(),
                message_id: message.to_owned(),
                program: PathBuf::from("/bin/sleep"),
                args: vec!["30".into()],
                cwd: directory.path().to_path_buf(),
                max_runtime: Duration::from_secs(60),
            }));
        };
        launch(MESSAGE);
        launch(&uuid::Uuid::new_v4().to_string());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(lock(&supervisor.shared).running.contains(BINDING)) {
            assert!(Instant::now() < deadline, "not started");
            thread::sleep(Duration::from_millis(5));
        }
        supervisor.stop_closed(connection);
        thread::sleep(SUPERVISOR_POLL * 4);
        assert_eq!(supervisor.busy().len(), 2, "one runs and one waits");
        connection.execute(change, []).expect("change");
        supervisor.stop_closed(connection);
        while !supervisor.busy().is_empty() {
            assert!(Instant::now() < deadline, "still busy");
            thread::sleep(Duration::from_millis(5));
        }
        let cancelled: i64 = connection
            .query_row(
                "SELECT count(*) FROM wake_records
                 WHERE wake_outcome = 'cancelled' AND failure_class = ?1",
                [class],
                |row| row.get(0),
            )
            .expect("records");
        assert_eq!(cancelled, 2, "{change}");
    }

    /// Two agents at once would overwrite each other's work.
    #[cfg(unix)]
    #[test]
    fn a_launch_waits_for_the_one_before_it() {
        let directory = tempfile::tempdir().expect("folder");
        let log = directory.path().join("log");
        let mut supervisor = WakeSupervisor::start();
        let launch = |script: &str| LaunchRequest {
            binding_id: BINDING.to_owned(),
            channel_id: CHANNEL.to_owned(),
            message_id: MESSAGE.to_owned(),
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".into(),
                script.into(),
                "sh".into(),
                log.display().to_string(),
            ],
            cwd: directory.path().to_path_buf(),
            max_runtime: Duration::from_secs(30),
        };
        let started = |supervisor: &WakeSupervisor| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                assert!(Instant::now() < deadline, "not started");
                match supervisor.try_report() {
                    Some(WakeReport::Started { .. }) => return,
                    _ => thread::sleep(Duration::from_millis(5)),
                }
            }
        };
        assert!(supervisor.submit(launch("sleep 0.5; echo first >> \"$1\"")));
        started(&supervisor);
        assert!(!supervisor.waits(BINDING));
        assert!(supervisor.submit(launch("echo second >> \"$1\"; sleep 30")));
        assert!(supervisor.waits(BINDING), "the first one still runs");
        started(&supervisor);
        assert!(!supervisor.waits(BINDING));
        let deadline = Instant::now() + Duration::from_secs(10);
        let read = || std::fs::read_to_string(&log).unwrap_or_default();
        while !read().contains("second") && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(read(), "first\nsecond\n");
        // A cancelled one waits no longer.
        assert!(supervisor.submit(launch("echo third >> \"$1\"")));
        supervisor.cancel(&[BINDING.to_owned()]);
        while supervisor.waits(BINDING) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!supervisor.waits(BINDING));
        supervisor.stop();
        assert!(!read().contains("third"));
    }

    /// One folder can belong to an agent in each of two channels.
    #[cfg(unix)]
    #[test]
    fn two_bindings_of_one_folder_take_turns() {
        let folder = tempfile::tempdir().expect("folder");
        let elsewhere = tempfile::tempdir().expect("folder");
        let log = folder.path().join("log");
        let mut supervisor = WakeSupervisor::start();
        let launch = |binding: &str, cwd: &Path, script: &str| LaunchRequest {
            binding_id: binding.to_owned(),
            channel_id: CHANNEL.to_owned(),
            message_id: MESSAGE.to_owned(),
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".into(),
                script.into(),
                "sh".into(),
                log.display().to_string(),
            ],
            cwd: cwd.to_path_buf(),
            max_runtime: Duration::from_secs(30),
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        let started = |supervisor: &WakeSupervisor| loop {
            assert!(Instant::now() < deadline, "not started");
            match supervisor.try_report() {
                Some(WakeReport::Started { binding_id, .. }) => return binding_id,
                _ => thread::sleep(Duration::from_millis(5)),
            }
        };
        let first = "sleep 1; echo first >> \"$1\"";
        assert!(supervisor.submit(launch("one", folder.path(), first)));
        assert_eq!(started(&supervisor), "one");
        assert!(supervisor.submit(launch("two", folder.path(), "echo second >> \"$1\"")));
        assert!(supervisor.submit(launch("three", elsewhere.path(), "true")));
        assert_eq!(started(&supervisor), "three", "another folder is free");
        assert!(supervisor.waits("two"));
        assert_eq!(started(&supervisor), "two");
        let read = || std::fs::read_to_string(&log).unwrap_or_default();
        while !read().contains("second") && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(read(), "first\nsecond\n");
        supervisor.stop();
    }

    /// `session launch` closes its session when it is asked to end.
    #[cfg(unix)]
    #[test]
    fn a_launcher_is_asked_to_end_before_it_is_killed() {
        for by_stop in [false, true] {
            let directory = tempfile::tempdir().expect("folder");
            let ready = directory.path().join("ready");
            let ended = directory.path().join("ended");
            let mut supervisor = WakeSupervisor::start();
            assert!(supervisor.submit(LaunchRequest {
                binding_id: BINDING.to_owned(),
                channel_id: CHANNEL.to_owned(),
                message_id: MESSAGE.to_owned(),
                program: PathBuf::from("/bin/sh"),
                args: vec![
                "-c".into(),
                "trap 'echo ended > ended; exit' TERM; echo > ready; while :; do sleep 0.05; done"
                    .into(),
            ],
                cwd: directory.path().to_path_buf(),
                max_runtime: Duration::from_secs(60),
            }));
            let wait = |path: &Path| {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !path.exists() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                path.exists()
            };
            assert!(wait(&ready));
            if by_stop {
                supervisor.stop();
            } else {
                supervisor.cancel(&[BINDING.to_owned()]);
            }
            assert!(wait(&ended), "it had time to end");
            supervisor.stop();
        }
    }

    #[cfg(unix)]
    #[test]
    fn stop_closed_cancels_remote_peer_binding_on_running_channel() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = Journal::open(dir.path().join("j.sqlite3")).expect("journal");
        let connection = journal.connection();
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, name, desired_state, observed_state, created_at, updated_at)
                 VALUES (?1, 'chan', 'running', 'running', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![CHANNEL],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'a', '2026-01-01T00:00:00Z')",
                params![AGENT],
            )
            .unwrap();
        // Demoted to remote_peer while channel remains running and binding enabled.
        connection
            .execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, origin, joined_at)
                 VALUES (?1, ?2, 'a', 'remote_peer', '2026-01-01T00:00:00Z')",
                params![CHANNEL, AGENT],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO bindings (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
                 VALUES (?1, ?2, ?3, '/tmp/peer-root', 1, '2026-01-01T00:00:00Z')",
                params![BINDING, CHANNEL, AGENT],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO wake_records
                 (channel_id, binding_id, agent_id, message_id, received_at, notified_at,
                  wake_requested_at, wake_outcome, updated_at)
                 VALUES (?1, ?2, ?3, ?4, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', 'launched', '2026-01-01T00:00:00Z')",
                params![CHANNEL, BINDING, AGENT, MESSAGE],
            )
            .unwrap();

        let ready = dir.path().join("ready");
        let ended = dir.path().join("ended");
        let mut supervisor = WakeSupervisor::start();
        assert!(supervisor.submit(LaunchRequest {
            binding_id: BINDING.to_owned(),
            channel_id: CHANNEL.to_owned(),
            message_id: MESSAGE.to_owned(),
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".into(),
                "trap 'echo ended > ended; exit' TERM; echo > ready; while :; do sleep 0.05; done"
                    .into(),
            ],
            cwd: dir.path().to_path_buf(),
            max_runtime: Duration::from_secs(60),
        }));
        let wait = |path: &Path| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !path.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            path.exists()
        };
        assert!(wait(&ready));

        // SC38-003: stop_closed must cancel the remote_peer binding's wake
        // record with CLASS_MEMBERSHIP_REVOKED and stop its running launcher.
        supervisor.stop_closed(connection);
        assert!(wait(&ended), "remote_peer launcher must be stopped");
        let (outcome, class): (Option<String>, Option<String>) = connection
            .query_row(
                "SELECT wake_outcome, failure_class FROM wake_records WHERE binding_id = ?1",
                params![BINDING],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(outcome.as_deref(), Some(OUTCOME_CANCELLED));
        assert_eq!(class.as_deref(), Some(CLASS_MEMBERSHIP_REVOKED));
        supervisor.stop();
    }
}
