//! Foreground local service and bounded JSON version 1 native IPC.
//!
//! One process owns a private state directory. It takes a file lock before
//! opening the journal or replacing a stale endpoint. Unix clients verify the
//! peer UID and Windows clients verify the peer user SID before exchanging
//! content. The same dispatch serves every platform.

use crate::bindings;
use crate::domain::{self, Envelope, ErrorBody};
use crate::ipc::{self, Connection, JOURNAL_FILE, PROTOCOL_VERSION, REQUEST_LIMIT, RESPONSE_LIMIT};
use crate::journal::Journal;
use crate::lifecycle::{Lifecycle, LifecycleError, Preferences};
use crate::messages;
use crate::session::{self, Sessions};
use crate::snapshot;
use crate::supervisor::{self, SupervisorError};
use serde_json::{Map, Value, json};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
pub enum ServiceError {
    Io(io::Error),
    Journal(crate::journal::JournalError),
    AlreadyRunning,
    #[allow(dead_code)] // Constructed on unsupported platforms.
    UnsupportedPlatform,
    InvalidStateDir(String),
    Lifecycle(LifecycleError),
    Supervisor(SupervisorError),
    Unavailable,
    PeerRejected,
    Protocol(String),
}

impl fmt::Display for ServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "local service I/O error: {error}"),
            Self::Journal(error) => write!(formatter, "journal error: {error}"),
            Self::AlreadyRunning => {
                write!(formatter, "another service owns this state directory")
            }
            Self::UnsupportedPlatform => {
                write!(
                    formatter,
                    "local service IPC is not supported on this platform yet"
                )
            }
            Self::InvalidStateDir(message) => {
                write!(formatter, "invalid service state directory: {message}")
            }
            Self::Lifecycle(error) => write!(formatter, "local service lifecycle error: {error}"),
            Self::Supervisor(error) => write!(formatter, "local service install error: {error}"),
            Self::Unavailable => write!(formatter, "the local service is not running"),
            Self::PeerRejected => write!(formatter, "the local peer is not the current user"),
            Self::Protocol(message) => write!(formatter, "protocol error: {message}"),
        }
    }
}

impl std::error::Error for ServiceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Journal(error) => Some(error),
            Self::Lifecycle(error) => Some(error),
            Self::Supervisor(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ServiceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ipc::Error> for ServiceError {
    fn from(error: ipc::Error) -> Self {
        match error {
            ipc::Error::Io(error) => Self::Io(error),
            ipc::Error::InvalidState(message) => Self::InvalidStateDir(message),
            ipc::Error::AlreadyRunning => Self::AlreadyRunning,
            ipc::Error::Unavailable => Self::Unavailable,
            ipc::Error::PeerRejected => Self::PeerRejected,
            ipc::Error::Disconnected => Self::Io(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the local client disconnected",
            )),
        }
    }
}

impl From<crate::journal::JournalError> for ServiceError {
    fn from(error: crate::journal::JournalError) -> Self {
        Self::Journal(error)
    }
}

impl From<rusqlite::Error> for ServiceError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Journal(crate::journal::JournalError::from(error))
    }
}

impl From<LifecycleError> for ServiceError {
    fn from(error: LifecycleError) -> Self {
        Self::Lifecycle(error)
    }
}

impl From<SupervisorError> for ServiceError {
    fn from(error: SupervisorError) -> Self {
        Self::Supervisor(error)
    }
}

/// Resolve the per-user state directory or an absolute POSTQUAY_HOME override.
pub fn state_dir() -> Result<PathBuf, ServiceError> {
    if let Some(home) = std::env::var_os("POSTQUAY_HOME") {
        let path = PathBuf::from(home);
        if !path.is_absolute() {
            return Err(ServiceError::InvalidStateDir(
                "POSTQUAY_HOME must be an absolute path".into(),
            ));
        }
        return Ok(path);
    }

    #[cfg(target_os = "macos")]
    {
        let home = home_dir()?;
        Ok(home.join("Library/Application Support/Postquay"))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(state) = std::env::var_os("XDG_STATE_HOME") {
            let state = PathBuf::from(state);
            if !state.is_absolute() {
                return Err(ServiceError::InvalidStateDir(
                    "XDG_STATE_HOME must be an absolute path".into(),
                ));
            }
            Ok(state.join("postquay"))
        } else {
            let home = home_dir()?;
            Ok(home.join(".local/state/postquay"))
        }
    }

    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| ServiceError::InvalidStateDir("LOCALAPPDATA is not set".into()))?;
        let local = PathBuf::from(local);
        if !local.is_absolute() {
            return Err(ServiceError::InvalidStateDir(
                "LOCALAPPDATA must be an absolute path".into(),
            ));
        }
        Ok(local.join("Postquay"))
    }

    #[cfg(not(any(unix, windows)))]
    {
        Err(ServiceError::UnsupportedPlatform)
    }
}

#[cfg(unix)]
fn home_dir() -> Result<PathBuf, ServiceError> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| ServiceError::InvalidStateDir("HOME is not set".into()))?;
    if !home.is_absolute() {
        return Err(ServiceError::InvalidStateDir(
            "HOME must be an absolute path".into(),
        ));
    }
    Ok(home)
}

/// Explicit start. Clears a durable manual stop before taking the service
/// lock and running in the foreground.
pub fn start() -> Result<(), ServiceError> {
    run_foreground(true)
}

/// Login supervisor entry point. A durable manual stop is honoured by exiting
/// successfully without opening the journal or endpoint.
pub fn run() -> Result<(), ServiceError> {
    run_foreground(false)
}

fn run_foreground(explicit_start: bool) -> Result<(), ServiceError> {
    let path = state_dir()?;
    let state = match ipc::ensure_state_dir(&path, true)? {
        Some(path) => path,
        None => unreachable!("start always creates the state directory"),
    };
    let _lock = ipc::acquire_lock(&state)?;
    let mut lifecycle = Lifecycle::load(&state)?;

    if !explicit_start && lifecycle.preferences().manual_stop {
        print_skipped(&state, lifecycle.preferences())?;
        return Ok(());
    }

    let journal_path = state.join(JOURNAL_FILE);
    ipc::refuse_reparse(&journal_path, "journal file")?;
    let mut journal = Journal::open(&journal_path)?;
    let schema_version = journal.schema_version()?;
    let mut listener = ipc::bind(&state)?;
    if explicit_start && let Err(error) = lifecycle.set_manual_stop(false) {
        listener.close();
        return Err(error.into());
    }
    print_ready(schema_version, &state, lifecycle.preferences())?;
    let mut sessions = Sessions::default();

    loop {
        let mut connection = match listener.accept() {
            Ok(connection) => connection,
            Err(ipc::Error::PeerRejected | ipc::Error::Disconnected) => continue,
            Err(error) => return Err(error.into()),
        };
        let (response, stop) =
            handle_connection(&mut connection, &mut journal, &mut lifecycle, &mut sessions);
        let _ = connection.send(response.to_string().as_bytes());
        let _ = connection.flush();
        if stop {
            break;
        }
    }

    listener.close();
    Ok(())
}

pub fn status() -> Result<Value, ServiceError> {
    request_with("status", json!({}), true)
}

pub fn state() -> Result<Value, ServiceError> {
    match request_with("state", json!({}), false) {
        Ok(value) => Ok(value),
        Err(ServiceError::Unavailable) => stopped_state_value(),
        Err(error) => Err(error),
    }
}

pub fn stop() -> Result<Value, ServiceError> {
    match request_with("stop", json!({}), false) {
        Ok(value) => Ok(value),
        Err(ServiceError::Unavailable) => offline_manual_stop(),
        Err(error) => Err(error),
    }
}

pub fn pause() -> Result<Value, ServiceError> {
    set_paused(true)
}

pub fn resume() -> Result<Value, ServiceError> {
    set_paused(false)
}

pub fn install_at_login() -> Result<Value, ServiceError> {
    let state = state_dir()?;
    let installation = supervisor::install(&state)?;
    Ok(Envelope::success(
        domain::request_id(),
        json!({"service": "local"}),
        json!({
            "installed_at_login": true,
            "changed": installation.changed,
            "unit_path": installation.unit_path.display().to_string(),
            "wants_path": installation.wants_path.display().to_string(),
        }),
    )
    .to_json())
}

pub fn uninstall_at_login() -> Result<Value, ServiceError> {
    let removal = supervisor::uninstall()?;
    Ok(Envelope::success(
        domain::request_id(),
        json!({"service": "local"}),
        json!({
            "installed_at_login": false,
            "changed": removal.changed,
            "unit_path": removal.unit_path.display().to_string(),
            "wants_path": removal.wants_path.display().to_string(),
        }),
    )
    .to_json())
}

pub fn channel_create(name: &str, agent: &str) -> Result<Value, ServiceError> {
    request_with(
        "channel_create",
        json!({"channel": name, "agent": agent}),
        false,
    )
}

pub fn channel_start(name: &str) -> Result<Value, ServiceError> {
    request_with("channel_start", json!({"channel": name}), false)
}

pub fn channel_stop(name: &str) -> Result<Value, ServiceError> {
    request_with("channel_stop", json!({"channel": name}), false)
}

pub fn bind(path: &str, channel: &str, agent: &str) -> Result<Value, ServiceError> {
    request_with(
        "bind",
        json!({"path": path, "channel": channel, "agent": agent}),
        false,
    )
}

pub fn session_launch(binding_id: &str, ttl_seconds: u64) -> Result<Value, ServiceError> {
    request_with(
        "session_launch",
        json!({"binding_id": binding_id, "ttl_seconds": ttl_seconds}),
        false,
    )
}

pub fn session_revoke(session_id: &str) -> Result<Value, ServiceError> {
    request_with("session_revoke", json!({"session_id": session_id}), false)
}

pub fn context(session: &str) -> Result<Value, ServiceError> {
    request_with("context", json!({"session": session}), false)
}

pub fn send(fields: Value) -> Result<Value, ServiceError> {
    request_with("send", fields, false)
}

pub fn reply(fields: Value) -> Result<Value, ServiceError> {
    request_with("reply", fields, false)
}

pub fn inbox(session: &str) -> Result<Value, ServiceError> {
    request_with("inbox", json!({"session": session}), false)
}

pub fn thread(session: &str, thread_id: &str) -> Result<Value, ServiceError> {
    request_with(
        "thread",
        json!({"session": session, "thread_id": thread_id}),
        false,
    )
}

pub fn receipt(session: &str, operation_id: &str) -> Result<Value, ServiceError> {
    request_with(
        "receipt",
        json!({"session": session, "operation_id": operation_id}),
        false,
    )
}

/// Read-only bounded operator snapshot used by the live terminal.
pub fn snapshot() -> Result<Value, ServiceError> {
    request_with("snapshot", json!({}), false)
}

fn installed_at_login() -> bool {
    supervisor::is_installed().unwrap_or(false)
}

fn lifecycle_value(
    request_id: String,
    state: &str,
    preferences: Preferences,
    installed: bool,
) -> Value {
    Envelope::success(
        request_id,
        json!({"service": "local"}),
        lifecycle_value_data(state, preferences, installed),
    )
    .to_json()
}

fn lifecycle_value_data(state: &str, preferences: Preferences, installed: bool) -> Value {
    json!({
        "state": state,
        "paused": preferences.paused,
        "manual_stop": preferences.manual_stop,
        "installed_at_login": installed,
    })
}

fn stopped_state_value() -> Result<Value, ServiceError> {
    let request_id = domain::request_id();
    let path = state_dir()?;
    let state = ipc::ensure_state_dir(&path, false)?;
    let preferences = match state {
        Some(state) => Lifecycle::load(&state)?.preferences(),
        None => Preferences::default(),
    };
    Ok(lifecycle_value(
        request_id,
        "stopped",
        preferences,
        installed_at_login(),
    ))
}

fn offline_manual_stop() -> Result<Value, ServiceError> {
    let request_id = domain::request_id();
    let path = state_dir()?;
    let state = match ipc::ensure_state_dir(&path, true)? {
        Some(state) => state,
        None => unreachable!("stop creates the state directory"),
    };
    match ipc::acquire_lock(&state) {
        Ok(_lock) => {
            let mut lifecycle = Lifecycle::load(&state)?;
            lifecycle.set_manual_stop(true)?;
            Ok(lifecycle_value(
                request_id,
                "stopped",
                lifecycle.preferences(),
                installed_at_login(),
            ))
        }
        Err(ipc::Error::AlreadyRunning) => request_with("stop", json!({}), false),
        Err(error) => Err(error.into()),
    }
}

fn set_paused(paused: bool) -> Result<Value, ServiceError> {
    let command = if paused { "pause" } else { "resume" };
    match request_with(command, json!({}), false) {
        Ok(value) => Ok(value),
        Err(ServiceError::Unavailable) => {
            let request_id = domain::request_id();
            let path = state_dir()?;
            let state = match ipc::ensure_state_dir(&path, true)? {
                Some(state) => state,
                None => unreachable!("pause and resume create the state directory"),
            };
            match ipc::acquire_lock(&state) {
                Ok(_lock) => {
                    let mut lifecycle = Lifecycle::load(&state)?;
                    lifecycle.set_paused(paused)?;
                    Ok(lifecycle_value(
                        request_id,
                        "stopped",
                        lifecycle.preferences(),
                        installed_at_login(),
                    ))
                }
                Err(ipc::Error::AlreadyRunning) => request_with(command, json!({}), false),
                Err(error) => Err(error.into()),
            }
        }
        Err(error) => Err(error),
    }
}

fn print_ready(
    schema_version: i64,
    state: &Path,
    preferences: Preferences,
) -> Result<(), ServiceError> {
    let envelope = Envelope::success(
        domain::request_id(),
        json!({"service": "local"}),
        json!({
            "state": "running",
            "pid": std::process::id(),
            "schema_version": schema_version,
            "state_dir": state.display().to_string(),
            "paused": preferences.paused,
            "manual_stop": preferences.manual_stop,
        }),
    );
    println!("{envelope}");
    io::stdout().flush()?;
    Ok(())
}

fn print_skipped(state: &Path, preferences: Preferences) -> Result<(), ServiceError> {
    let envelope = Envelope::success(
        domain::request_id(),
        json!({"service": "local"}),
        json!({
            "state": "skipped",
            "reason": "manual_stop",
            "state_dir": state.display().to_string(),
            "paused": preferences.paused,
            "manual_stop": preferences.manual_stop,
        }),
    );
    println!("{envelope}");
    io::stdout().flush()?;
    Ok(())
}

fn request_with(command: &str, fields: Value, allow_stopped: bool) -> Result<Value, ServiceError> {
    let request_id = domain::request_id();
    let path = state_dir()?;
    let state = match ipc::ensure_state_dir(&path, false)? {
        Some(path) => path,
        None => {
            return if allow_stopped {
                stopped_state_value()
            } else {
                Err(ServiceError::Unavailable)
            };
        }
    };
    let mut connection = match ipc::connect(&state) {
        Ok(connection) => connection,
        Err(ipc::Error::Unavailable) => {
            return if allow_stopped {
                stopped_state_value()
            } else {
                Err(ServiceError::Unavailable)
            };
        }
        Err(error) => return Err(error.into()),
    };

    let mut object = fields
        .as_object()
        .cloned()
        .ok_or_else(|| ServiceError::Protocol("request fields are not an object".into()))?;
    object.insert("version".into(), json!(PROTOCOL_VERSION));
    object.insert("request_id".into(), json!(request_id.clone()));
    object.insert("command".into(), json!(command));
    let request = Value::Object(object);
    let text = request.to_string();
    if text.len() > REQUEST_LIMIT {
        return Err(ServiceError::Protocol("request exceeds size limit".into()));
    }
    connection.send(text.as_bytes())?;
    connection.finish_send()?;

    let buffer = connection.recv(RESPONSE_LIMIT)?;
    // The response has been read; confirm it so the Windows server can
    // disconnect without discarding buffered pipe data.
    let _ = connection.acknowledge();
    let value: Value = serde_json::from_slice(&buffer)
        .map_err(|_| ServiceError::Protocol("response is not valid JSON".into()))?;
    validate_response(&value, &request_id)?;
    Ok(value)
}

fn validate_response(value: &Value, expected_id: &str) -> Result<(), ServiceError> {
    let object = value
        .as_object()
        .ok_or_else(|| ServiceError::Protocol("response is not an object".into()))?;
    if object.get("version").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
        return Err(ServiceError::Protocol("response version mismatch".into()));
    }
    if object.get("request_id").and_then(Value::as_str) != Some(expected_id) {
        return Err(ServiceError::Protocol(
            "response request ID mismatch".into(),
        ));
    }
    if !object.contains_key("context") {
        return Err(ServiceError::Protocol("response context is missing".into()));
    }
    match object.get("ok").and_then(Value::as_bool) {
        Some(true) => {
            if !object.get("data").is_some_and(Value::is_object) {
                return Err(ServiceError::Protocol("response data is missing".into()));
            }
            if object.contains_key("error") {
                return Err(ServiceError::Protocol(
                    "success response contains an error".into(),
                ));
            }
        }
        Some(false) => {
            if object.contains_key("data") {
                return Err(ServiceError::Protocol(
                    "failure response contains data".into(),
                ));
            }
            let error = object
                .get("error")
                .and_then(Value::as_object)
                .ok_or_else(|| ServiceError::Protocol("response error is missing".into()))?;
            if !error.get("code").is_some_and(Value::is_string)
                || !error.get("retryable").is_some_and(Value::is_boolean)
                || !error.get("description").is_some_and(Value::is_string)
            {
                return Err(ServiceError::Protocol(
                    "response error shape is invalid".into(),
                ));
            }
        }
        None => return Err(ServiceError::Protocol("response ok is missing".into())),
    }
    Ok(())
}

fn handle_connection(
    connection: &mut Connection,
    journal: &mut Journal,
    lifecycle: &mut Lifecycle,
    sessions: &mut Sessions,
) -> (Envelope, bool) {
    let buffer = match connection.recv(REQUEST_LIMIT) {
        Ok(buffer) => buffer,
        Err(ipc::Error::InvalidState(_)) => {
            return (failure(domain::request_id(), request_too_large()), false);
        }
        Err(_) => return (failure(domain::request_id(), invalid_request()), false),
    };
    let value: Value = match serde_json::from_slice(&buffer) {
        Ok(value) => value,
        Err(_) => return (failure(domain::request_id(), invalid_request()), false),
    };

    let request_id = match value.get("request_id").and_then(Value::as_str) {
        Some(id) => match Uuid::parse_str(id) {
            Ok(uuid) => uuid.to_string(),
            Err(_) => return (failure(domain::request_id(), invalid_request()), false),
        },
        None => return (failure(domain::request_id(), invalid_request()), false),
    };

    if value.get("version").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
        return (
            failure(
                request_id,
                ErrorBody::new(
                    "unsupported_protocol",
                    false,
                    "Only protocol version 1 is supported.",
                ),
            ),
            false,
        );
    }

    let command = match value.get("command").and_then(Value::as_str) {
        Some(command) => command,
        None => return (failure(request_id, invalid_request()), false),
    };

    let agent_command = matches!(
        command,
        "context" | "send" | "reply" | "inbox" | "thread" | "receipt"
    );
    if !agent_command && value.get("session").is_some() {
        return (failure(request_id, ErrorBody::operator_forbidden()), false);
    }
    let session_token = value
        .get("session")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if agent_command && session_token.is_none() {
        return (failure(request_id, ErrorBody::session_required()), false);
    }
    let session_token = session_token.unwrap_or_default();

    let handled = match command {
        "status" => match journal.schema_version() {
            Ok(schema_version) => {
                let preferences = lifecycle.preferences();
                (
                    success(
                        request_id,
                        json!({
                            "state": "running",
                            "pid": std::process::id(),
                            "schema_version": schema_version,
                            "paused": preferences.paused,
                            "manual_stop": preferences.manual_stop,
                        }),
                    ),
                    false,
                )
            }
            Err(_) => (failure(request_id, bindings::journal_error()), false),
        },
        "state" => match journal.schema_version() {
            Ok(schema_version) => {
                let preferences = lifecycle.preferences();
                (
                    success(
                        request_id,
                        json!({
                            "state": "running",
                            "pid": std::process::id(),
                            "schema_version": schema_version,
                            "paused": preferences.paused,
                            "manual_stop": preferences.manual_stop,
                            "installed_at_login": installed_at_login(),
                        }),
                    ),
                    false,
                )
            }
            Err(_) => (failure(request_id, bindings::journal_error()), false),
        },
        "pause" => match lifecycle.set_paused(true) {
            Ok(()) => (
                success(
                    request_id,
                    lifecycle_value_data("running", lifecycle.preferences(), installed_at_login()),
                ),
                false,
            ),
            Err(_) => (failure(request_id, lifecycle_error()), false),
        },
        "resume" => match lifecycle.set_paused(false) {
            Ok(()) => (
                success(
                    request_id,
                    lifecycle_value_data("running", lifecycle.preferences(), installed_at_login()),
                ),
                false,
            ),
            Err(_) => (failure(request_id, lifecycle_error()), false),
        },
        "stop" => match lifecycle.set_manual_stop(true) {
            Ok(()) => (
                success(
                    request_id,
                    lifecycle_value_data("stopped", lifecycle.preferences(), installed_at_login()),
                ),
                true,
            ),
            Err(_) => (failure(request_id, lifecycle_error()), false),
        },
        "session_launch" => {
            let result = (|| {
                if !cfg!(target_os = "linux") {
                    return Err(ErrorBody::unsupported_platform());
                }
                reject_fields(
                    &value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "binding_id",
                        "ttl_seconds",
                    ],
                )?;
                let binding_id = field(&value, "binding_id")?;
                let ttl_seconds = match value.get("ttl_seconds") {
                    Some(ttl) => ttl.as_u64().ok_or_else(ErrorBody::invalid_ttl)?,
                    None => session::DEFAULT_TTL_SECONDS,
                };
                let context = bindings::binding_context(journal.connection(), binding_id)?;
                let (grant, capability) = sessions.create(&context, ttl_seconds)?;
                let expires_in_seconds = grant.expires_in_seconds();
                let expires_at = grant.expires_at_epoch;
                Ok(json!({
                    "session_id": grant.session_id,
                    "instance_id": grant.instance_id,
                    "binding_id": grant.binding_id,
                    "channel_id": grant.channel_id,
                    "channel": grant.channel,
                    "generation": grant.generation,
                    "agent_id": grant.agent_id,
                    "agent": grant.agent,
                    "root": grant.root,
                    "actions": grant.actions,
                    "expires_in_seconds": expires_in_seconds,
                    "expires_at": expires_at,
                    "capability": capability,
                }))
            })();
            (command_result(request_id, result), false)
        }
        "session_revoke" => {
            let result = (|| {
                if !cfg!(target_os = "linux") {
                    return Err(ErrorBody::unsupported_platform());
                }
                reject_fields(&value, &["version", "request_id", "command", "session_id"])?;
                let session_id = field(&value, "session_id")?;
                let changed = sessions.revoke(session_id)?;
                Ok(json!({
                    "session_id": session_id,
                    "revoked": true,
                    "changed": changed,
                }))
            })();
            (command_result(request_id, result), false)
        }
        "snapshot" => {
            let result = (|| {
                reject_fields(&value, &["version", "request_id", "command"])?;
                let mut snapshot = snapshot::snapshot(journal.connection())?;
                let preferences = lifecycle.preferences();
                if let Some(object) = snapshot.as_object_mut() {
                    object.insert("paused".into(), json!(preferences.paused));
                    object.insert("manual_stop".into(), json!(preferences.manual_stop));
                }
                Ok(snapshot)
            })();
            (command_result(request_id, result), false)
        }
        "channel_create" => {
            let result = (|| {
                let channel = field(&value, "channel")?;
                let agent = field(&value, "agent")?;
                bindings::create_channel(journal.connection_mut(), channel, agent)
            })();
            (command_result(request_id, result), false)
        }
        "channel_start" => {
            let result = field(&value, "channel").and_then(|channel| {
                bindings::set_channel_state(journal.connection(), channel, "running")
            });
            (command_result(request_id, result), false)
        }
        "channel_stop" => {
            let result = field(&value, "channel").and_then(|channel| {
                bindings::set_channel_state(journal.connection(), channel, "stopped")
            });
            (command_result(request_id, result), false)
        }
        "bind" => {
            let result = (|| {
                let path = field(&value, "path")?;
                let channel = field(&value, "channel")?;
                let agent = field(&value, "agent")?;
                bindings::bind_path(journal.connection_mut(), path, channel, agent)
            })();
            (command_result(request_id, result), false)
        }
        "context" => {
            let result = (|| {
                reject_fields(&value, &["version", "request_id", "command", "session"])?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "context")?;
                Ok(context_with_session(&context, &grant))
            })();
            match result {
                Ok(context) => (Envelope::success(request_id, context, json!({})), false),
                Err(error) => (failure(request_id, error), false),
            }
        }
        "send" => {
            let result = (|| {
                reject_fields(
                    &value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "session",
                        "operation_id",
                        "to",
                        "kind",
                        "subject",
                        "body",
                        "requires_response",
                    ],
                )?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "send")?;
                if lifecycle.preferences().paused {
                    return Err(service_paused());
                }
                let data = messages::send(journal.connection_mut(), &context, &payload(&value))?;
                Ok((context_with_session(&context, &grant), data))
            })();
            context_command(request_id, result)
        }
        "reply" => {
            let result = (|| {
                reject_fields(
                    &value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "session",
                        "operation_id",
                        "parent_id",
                        "kind",
                        "body",
                        "requires_response",
                    ],
                )?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "reply")?;
                if lifecycle.preferences().paused {
                    return Err(service_paused());
                }
                let data = messages::reply(journal.connection_mut(), &context, &payload(&value))?;
                Ok((context_with_session(&context, &grant), data))
            })();
            context_command(request_id, result)
        }
        "inbox" => {
            let result = (|| {
                reject_fields(&value, &["version", "request_id", "command", "session"])?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "inbox")?;
                let data = messages::inbox(journal.connection(), &context)?;
                Ok((context_with_session(&context, &grant), data))
            })();
            context_command(request_id, result)
        }
        "thread" => {
            let result = (|| {
                reject_fields(
                    &value,
                    &["version", "request_id", "command", "session", "thread_id"],
                )?;
                let thread_id = field(&value, "thread_id")?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "thread")?;
                let data = messages::thread(journal.connection(), &context, thread_id)?;
                Ok((context_with_session(&context, &grant), data))
            })();
            context_command(request_id, result)
        }
        "receipt" => {
            let result = (|| {
                reject_fields(
                    &value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "session",
                        "operation_id",
                    ],
                )?;
                let operation_id = field(&value, "operation_id")?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "receipt")?;
                let data = messages::receipt(journal.connection(), &context, operation_id)?;
                Ok((context_with_session(&context, &grant), data))
            })();
            context_command(request_id, result)
        }
        _ => (
            failure(
                request_id,
                ErrorBody::new(
                    "unsupported_command",
                    false,
                    "The service command is not supported.",
                ),
            ),
            false,
        ),
    };
    (limit_response(handled.0), handled.1)
}

fn authorize_session(
    sessions: &mut Sessions,
    capability: &str,
    journal: &Journal,
    action: &str,
) -> Result<(bindings::Context, session::Grant), ErrorBody> {
    let grant = sessions.authorize(capability)?;
    let context = bindings::validate_session_context(journal.connection(), &grant, action)?;
    Ok((context, grant))
}

fn context_with_session(context: &bindings::Context, grant: &session::Grant) -> Value {
    let mut value = context.to_json();
    if let Some(object) = value.as_object_mut() {
        object.insert("session_id".into(), json!(grant.session_id.clone()));
        object.insert("instance_id".into(), json!(grant.instance_id.clone()));
        object.insert(
            "session_expires_in_seconds".into(),
            json!(grant.expires_in_seconds()),
        );
        object.insert("session_expires_at".into(), json!(grant.expires_at_epoch));
        object.insert("actions".into(), json!(grant.actions.clone()));
    }
    value
}

fn limit_response(response: Envelope) -> Envelope {
    if response.to_string().len() > RESPONSE_LIMIT {
        failure(response.request_id.clone(), response_too_large())
    } else {
        response
    }
}

fn reject_fields(value: &Value, allowed: &[&str]) -> Result<(), ErrorBody> {
    let object = value.as_object().ok_or_else(invalid_request)?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid_request());
    }
    Ok(())
}

fn payload(value: &Value) -> Map<String, Value> {
    let mut object = value.as_object().cloned().unwrap_or_default();
    for key in ["version", "request_id", "command", "session"] {
        object.remove(key);
    }
    object
}

fn success(request_id: String, data: Value) -> Envelope {
    Envelope::success(request_id, json!({"service": "local"}), data)
}

fn command_result(request_id: String, result: Result<Value, ErrorBody>) -> Envelope {
    match result {
        Ok(data) => success(request_id, data),
        Err(error) => failure(request_id, error),
    }
}

fn context_command(
    request_id: String,
    result: Result<(Value, Value), ErrorBody>,
) -> (Envelope, bool) {
    match result {
        Ok((context, data)) => (Envelope::success(request_id, context, data), false),
        Err(error) => (failure(request_id, error), false),
    }
}

fn failure(request_id: String, error: ErrorBody) -> Envelope {
    Envelope::failure(request_id, error)
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, ErrorBody> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(invalid_request)
}

fn invalid_request() -> ErrorBody {
    ErrorBody::new("invalid_request", false, "The request is invalid.")
}

fn lifecycle_error() -> ErrorBody {
    ErrorBody::new(
        "lifecycle_error",
        false,
        "The service lifecycle state could not be saved.",
    )
}

fn service_paused() -> ErrorBody {
    ErrorBody::new(
        "service_paused",
        true,
        "The local service is paused. Resume before sending.",
    )
}

fn request_too_large() -> ErrorBody {
    ErrorBody::new(
        "request_too_large",
        false,
        "The request exceeds the size limit.",
    )
}

fn response_too_large() -> ErrorBody {
    ErrorBody::new(
        "response_too_large",
        false,
        "The result exceeds the local response limit.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn success_response(request_id: &str) -> Value {
        json!({
            "version": PROTOCOL_VERSION,
            "ok": true,
            "request_id": request_id,
            "context": {"service": "local"},
            "data": {"state": "running"},
        })
    }

    #[test]
    fn accepts_a_matching_response() {
        let id = crate::domain::request_id();
        assert!(validate_response(&success_response(&id), &id).is_ok());
    }

    #[test]
    fn rejects_a_response_with_the_wrong_version() {
        let id = crate::domain::request_id();
        let mut value = success_response(&id);
        value["version"] = json!(PROTOCOL_VERSION + 1);
        assert!(matches!(
            validate_response(&value, &id),
            Err(ServiceError::Protocol(_))
        ));
    }

    #[test]
    fn rejects_a_response_with_the_wrong_request_id() {
        let id = crate::domain::request_id();
        let mut value = success_response(&id);
        value["request_id"] = json!(crate::domain::request_id());
        assert!(matches!(
            validate_response(&value, &id),
            Err(ServiceError::Protocol(_))
        ));
    }

    #[test]
    fn rejects_a_success_response_without_data() {
        let id = crate::domain::request_id();
        let mut value = success_response(&id);
        value.as_object_mut().unwrap().remove("data");
        assert!(matches!(
            validate_response(&value, &id),
            Err(ServiceError::Protocol(_))
        ));
    }

    #[test]
    fn rejects_a_failure_response_without_the_error_shape() {
        let id = crate::domain::request_id();
        let value = json!({
            "version": PROTOCOL_VERSION,
            "ok": false,
            "request_id": id,
            "context": null,
            "error": {"code": "invalid_request"},
        });
        assert!(matches!(
            validate_response(&value, &id),
            Err(ServiceError::Protocol(_))
        ));
    }
}
