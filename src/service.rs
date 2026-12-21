//! Foreground local service and bounded JSON version 1 Unix IPC.
//!
//! One process owns a private state directory. It takes a file lock before
//! opening the journal or replacing a stale socket. Clients verify the same
//! private directory before connecting. Windows IPC is deferred to F-013.

use crate::domain::Envelope;
use serde_json::Value;
use std::fmt;
use std::io;
use std::path::PathBuf;

#[cfg(unix)]
use crate::bindings;
#[cfg(unix)]
use crate::domain::{self, ErrorBody};
#[cfg(unix)]
use crate::journal::Journal;
#[cfg(unix)]
use crate::messages;
#[cfg(unix)]
use serde_json::{Map, json};
#[cfg(unix)]
use std::fs::{DirBuilder, File, OpenOptions};
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::net::Shutdown;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use uuid::Uuid;

#[cfg(unix)]
const PROTOCOL_VERSION: u64 = 1;
#[cfg(unix)]
const REQUEST_LIMIT: usize = 256 * 1024;
#[cfg(unix)]
const RESPONSE_LIMIT: usize = 1024 * 1024;
#[cfg(unix)]
const IO_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const LOCK_FILE: &str = "service.lock";
#[cfg(unix)]
const SOCKET_FILE: &str = "service.sock";
#[cfg(unix)]
const JOURNAL_FILE: &str = "journal.sqlite";

#[derive(Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
pub enum ServiceError {
    Io(io::Error),
    Journal(crate::journal::JournalError),
    AlreadyRunning,
    #[allow(dead_code)] // Constructed on unsupported platforms.
    UnsupportedPlatform,
    InvalidStateDir(String),
    #[cfg(unix)]
    Unavailable,
    #[cfg(unix)]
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
            #[cfg(unix)]
            Self::Unavailable => write!(formatter, "the local service is not running"),
            #[cfg(unix)]
            Self::Protocol(message) => write!(formatter, "protocol error: {message}"),
        }
    }
}

impl std::error::Error for ServiceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Journal(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ServiceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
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

/// Resolve the per-user state directory or an absolute POSTQUAY_HOME override.
#[cfg_attr(not(unix), allow(dead_code))]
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

#[cfg(unix)]
pub fn start() -> Result<(), ServiceError> {
    let state = match ensure_private_state_dir(true)? {
        Some(path) => path,
        None => unreachable!("start always creates the state directory"),
    };
    let _lock = acquire_lock(&state)?;
    let socket = state.join(SOCKET_FILE);
    remove_stale_socket(&socket)?;

    let journal_path = state.join(JOURNAL_FILE);
    refuse_symlink(&journal_path, "journal file")?;
    let mut journal = Journal::open(&journal_path)?;
    let schema_version = journal.schema_version()?;
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    print_ready(schema_version, &state)?;

    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_read_timeout(Some(IO_TIMEOUT))?;
                stream.set_write_timeout(Some(IO_TIMEOUT))?;
                let (response, stop) = handle_connection(&mut stream, &mut journal);
                let _ = stream.write_all(response.to_string().as_bytes());
                let _ = stream.flush();
                if stop {
                    break;
                }
            }
            Err(error) => return Err(error.into()),
        }
    }

    let _ = std::fs::remove_file(&socket);
    Ok(())
}

#[cfg(not(unix))]
pub fn start() -> Result<(), ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn status() -> Result<Value, ServiceError> {
    request_with("status", json!({}), true)
}

#[cfg(not(unix))]
pub fn status() -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn stop() -> Result<Value, ServiceError> {
    request_with("stop", json!({}), true)
}

#[cfg(not(unix))]
pub fn stop() -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn channel_create(name: &str, agent: &str) -> Result<Value, ServiceError> {
    request_with(
        "channel_create",
        json!({"channel": name, "agent": agent}),
        false,
    )
}

#[cfg(not(unix))]
pub fn channel_create(_name: &str, _agent: &str) -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn channel_start(name: &str) -> Result<Value, ServiceError> {
    request_with("channel_start", json!({"channel": name}), false)
}

#[cfg(not(unix))]
pub fn channel_start(_name: &str) -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn channel_stop(name: &str) -> Result<Value, ServiceError> {
    request_with("channel_stop", json!({"channel": name}), false)
}

#[cfg(not(unix))]
pub fn channel_stop(_name: &str) -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn bind(path: &str, channel: &str, agent: &str) -> Result<Value, ServiceError> {
    request_with(
        "bind",
        json!({"path": path, "channel": channel, "agent": agent}),
        false,
    )
}

#[cfg(not(unix))]
pub fn bind(_path: &str, _channel: &str, _agent: &str) -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn context(cwd: &str) -> Result<Value, ServiceError> {
    request_with("context", json!({"cwd": cwd}), false)
}

#[cfg(not(unix))]
pub fn context(_cwd: &str) -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn send(fields: Value) -> Result<Value, ServiceError> {
    request_with("send", fields, false)
}

#[cfg(not(unix))]
pub fn send(_fields: Value) -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn reply(fields: Value) -> Result<Value, ServiceError> {
    request_with("reply", fields, false)
}

#[cfg(not(unix))]
pub fn reply(_fields: Value) -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn inbox(cwd: &str) -> Result<Value, ServiceError> {
    request_with("inbox", json!({"cwd": cwd}), false)
}

#[cfg(not(unix))]
pub fn inbox(_cwd: &str) -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn thread(cwd: &str, thread_id: &str) -> Result<Value, ServiceError> {
    request_with("thread", json!({"cwd": cwd, "thread_id": thread_id}), false)
}

#[cfg(not(unix))]
pub fn thread(_cwd: &str, _thread_id: &str) -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
pub fn receipt(cwd: &str, operation_id: &str) -> Result<Value, ServiceError> {
    request_with(
        "receipt",
        json!({"cwd": cwd, "operation_id": operation_id}),
        false,
    )
}

#[cfg(not(unix))]
pub fn receipt(_cwd: &str, _operation_id: &str) -> Result<Value, ServiceError> {
    Err(ServiceError::UnsupportedPlatform)
}

#[cfg(unix)]
fn ensure_private_state_dir(create: bool) -> Result<Option<PathBuf>, ServiceError> {
    let path = state_dir()?;
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(ServiceError::InvalidStateDir(
                    "state directory is a symlink".into(),
                ));
            }
            if !metadata.is_dir() {
                return Err(ServiceError::InvalidStateDir(
                    "state path is not a directory".into(),
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&path)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        }
        Err(error) => return Err(error.into()),
    }
    verify_private_dir(&path)?;
    Ok(Some(path))
}

#[cfg(unix)]
fn verify_private_dir(path: &Path) -> Result<(), ServiceError> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ServiceError::InvalidStateDir(
            "state directory must be a real directory".into(),
        ));
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(ServiceError::InvalidStateDir(
            "state directory must be owned by the current user".into(),
        ));
    }
    let mode = metadata.permissions().mode();
    if mode & 0o077 != 0 || mode & 0o700 != 0o700 {
        return Err(ServiceError::InvalidStateDir(
            "state directory must be owner-only".into(),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn refuse_symlink(path: &Path, label: &str) -> Result<(), ServiceError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(ServiceError::InvalidStateDir(
            format!("{label} is a symlink"),
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn acquire_lock(state: &Path) -> Result<File, ServiceError> {
    let path = state.join(LOCK_FILE);
    refuse_symlink(&path, "lock file")?;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    let file = options.open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(ServiceError::AlreadyRunning),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

#[cfg(unix)]
fn remove_stale_socket(path: &Path) -> Result<(), ServiceError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(ServiceError::InvalidStateDir(
                    "endpoint path is not a socket".into(),
                ));
            }
            std::fs::remove_file(path)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(unix)]
fn print_ready(schema_version: i64, state: &Path) -> Result<(), ServiceError> {
    let envelope = Envelope::success(
        domain::request_id(),
        json!({"service": "local"}),
        json!({
            "state": "running",
            "pid": std::process::id(),
            "schema_version": schema_version,
            "state_dir": state.display().to_string(),
        }),
    );
    println!("{envelope}");
    io::stdout().flush()?;
    Ok(())
}

#[cfg(unix)]
fn request_with(command: &str, fields: Value, allow_stopped: bool) -> Result<Value, ServiceError> {
    let request_id = domain::request_id();
    let state = match ensure_private_state_dir(false)? {
        Some(path) => path,
        None => {
            return if allow_stopped {
                Ok(stopped_value(request_id))
            } else {
                Err(ServiceError::Unavailable)
            };
        }
    };
    let socket = state.join(SOCKET_FILE);
    let mut stream = match UnixStream::connect(&socket) {
        Ok(stream) => stream,
        Err(error) if is_not_running(&error) => {
            return if allow_stopped {
                Ok(stopped_value(request_id))
            } else {
                Err(ServiceError::Unavailable)
            };
        }
        Err(error) => return Err(error.into()),
    };
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;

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
    stream.write_all(text.as_bytes())?;
    stream.shutdown(Shutdown::Write)?;

    let mut buffer = Vec::new();
    stream
        .take(RESPONSE_LIMIT as u64 + 1)
        .read_to_end(&mut buffer)?;
    if buffer.len() > RESPONSE_LIMIT {
        return Err(ServiceError::Protocol("response exceeds size limit".into()));
    }
    let value: Value = serde_json::from_slice(&buffer)
        .map_err(|_| ServiceError::Protocol("response is not valid JSON".into()))?;
    validate_response(&value, &request_id)?;
    Ok(value)
}

#[cfg(unix)]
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

#[cfg(unix)]
fn is_not_running(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

#[cfg(unix)]
fn stopped_value(request_id: String) -> Value {
    Envelope::success(
        request_id,
        json!({"service": "local"}),
        json!({"state": "stopped"}),
    )
    .to_json()
}

#[cfg(unix)]
fn handle_connection(stream: &mut UnixStream, journal: &mut Journal) -> (Envelope, bool) {
    let mut buffer = Vec::new();
    let mut reader = stream.take(REQUEST_LIMIT as u64 + 1);
    if reader.read_to_end(&mut buffer).is_err() {
        return (failure(domain::request_id(), invalid_request()), false);
    }
    if buffer.len() > REQUEST_LIMIT {
        return (failure(domain::request_id(), request_too_large()), false);
    }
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

    let handled = match command {
        "status" => match journal.schema_version() {
            Ok(schema_version) => (
                success(
                    request_id,
                    json!({
                        "state": "running",
                        "pid": std::process::id(),
                        "schema_version": schema_version,
                    }),
                ),
                false,
            ),
            Err(_) => (failure(request_id, bindings::journal_error()), false),
        },
        "stop" => (success(request_id, json!({"state": "stopped"})), true),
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
                let cwd = field(&value, "cwd")?;
                if !payload(&value).is_empty() {
                    return Err(invalid_request());
                }
                bindings::resolve_context(journal.connection(), cwd)
                    .map(|context| context.to_json())
            })();
            match result {
                Ok(context) => (Envelope::success(request_id, context, json!({})), false),
                Err(error) => (failure(request_id, error), false),
            }
        }
        "send" => {
            let result = (|| {
                let cwd = field(&value, "cwd")?;
                let context = bindings::resolve_context(journal.connection(), cwd)?;
                let context_json = context.to_json();
                let data = messages::send(journal.connection_mut(), &context, &payload(&value))?;
                Ok((context_json, data))
            })();
            context_command(request_id, result)
        }
        "reply" => {
            let result = (|| {
                let cwd = field(&value, "cwd")?;
                let context = bindings::resolve_context(journal.connection(), cwd)?;
                let context_json = context.to_json();
                let data = messages::reply(journal.connection_mut(), &context, &payload(&value))?;
                Ok((context_json, data))
            })();
            context_command(request_id, result)
        }
        "inbox" => {
            let result = (|| {
                let cwd = field(&value, "cwd")?;
                let context = bindings::resolve_context(journal.connection(), cwd)?;
                reject_fields(&value, &["version", "request_id", "command", "cwd"])?;
                let context_json = context.to_json();
                let data = messages::inbox(journal.connection(), &context)?;
                Ok((context_json, data))
            })();
            context_command(request_id, result)
        }
        "thread" => {
            let result = (|| {
                let cwd = field(&value, "cwd")?;
                let thread_id = field(&value, "thread_id")?;
                let context = bindings::resolve_context(journal.connection(), cwd)?;
                reject_fields(
                    &value,
                    &["version", "request_id", "command", "cwd", "thread_id"],
                )?;
                let context_json = context.to_json();
                let data = messages::thread(journal.connection(), &context, thread_id)?;
                Ok((context_json, data))
            })();
            context_command(request_id, result)
        }
        "receipt" => {
            let result = (|| {
                let cwd = field(&value, "cwd")?;
                let operation_id = field(&value, "operation_id")?;
                let context = bindings::resolve_context(journal.connection(), cwd)?;
                reject_fields(
                    &value,
                    &["version", "request_id", "command", "cwd", "operation_id"],
                )?;
                let context_json = context.to_json();
                let data = messages::receipt(journal.connection(), &context, operation_id)?;
                Ok((context_json, data))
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

#[cfg(unix)]
fn limit_response(response: Envelope) -> Envelope {
    if response.to_string().len() > RESPONSE_LIMIT {
        failure(response.request_id.clone(), response_too_large())
    } else {
        response
    }
}

#[cfg(unix)]
fn reject_fields(value: &Value, allowed: &[&str]) -> Result<(), ErrorBody> {
    let object = value.as_object().ok_or_else(invalid_request)?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid_request());
    }
    Ok(())
}

#[cfg(unix)]
fn payload(value: &Value) -> Map<String, Value> {
    let mut object = value.as_object().cloned().unwrap_or_default();
    for key in ["version", "request_id", "command", "cwd"] {
        object.remove(key);
    }
    object
}

#[cfg(unix)]
fn success(request_id: String, data: Value) -> Envelope {
    Envelope::success(request_id, json!({"service": "local"}), data)
}

#[cfg(unix)]
fn command_result(request_id: String, result: Result<Value, ErrorBody>) -> Envelope {
    match result {
        Ok(data) => success(request_id, data),
        Err(error) => failure(request_id, error),
    }
}

#[cfg(unix)]
fn context_command(
    request_id: String,
    result: Result<(Value, Value), ErrorBody>,
) -> (Envelope, bool) {
    match result {
        Ok((context, data)) => (Envelope::success(request_id, context, data), false),
        Err(error) => (failure(request_id, error), false),
    }
}

#[cfg(unix)]
fn failure(request_id: String, error: ErrorBody) -> Envelope {
    Envelope::failure(request_id, error)
}

#[cfg(unix)]
fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, ErrorBody> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(invalid_request)
}

#[cfg(unix)]
fn invalid_request() -> ErrorBody {
    ErrorBody::new("invalid_request", false, "The request is invalid.")
}

#[cfg(unix)]
fn request_too_large() -> ErrorBody {
    ErrorBody::new(
        "request_too_large",
        false,
        "The request exceeds the size limit.",
    )
}

#[cfg(unix)]
fn response_too_large() -> ErrorBody {
    ErrorBody::new(
        "response_too_large",
        false,
        "The result exceeds the local response limit.",
    )
}

#[cfg(all(test, unix))]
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
