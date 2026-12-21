//! Foreground local service and bounded JSON version 1 native IPC.
//!
//! One process owns a private state directory. It takes a file lock before
//! opening the journal or replacing a stale endpoint. Unix clients verify the
//! peer UID and Windows clients verify the peer user SID before exchanging
//! content. The same dispatch serves every platform.

use crate::bindings;
use crate::client::credential::{
    CredentialError, CredentialStore, KeyringStore, StoreStatus, credential_ref,
};
use crate::client::http::{AuthHttp, UreqAuthHttp};
use crate::client::{self, ClientError};
use crate::domain::{self, Envelope, ErrorBody};
use crate::ipc::{self, Connection, JOURNAL_FILE, PROTOCOL_VERSION, REQUEST_LIMIT, RESPONSE_LIMIT};
use crate::journal::Journal;
use crate::lifecycle::{Lifecycle, LifecycleError, Preferences};
use crate::messages;
use crate::profiles::{self, ProfileRuntime, RuntimeProfile};
use crate::session::{self, Sessions};
use crate::snapshot;
use crate::supervisor::{self, SupervisorError};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;
use zeroize::Zeroizing;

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
    let store = KeyringStore;
    let auth_http = UreqAuthHttp;
    let mut profiles = ProfileRuntime::restore(journal.connection_mut(), &store, SystemTime::now())
        .map_err(|error| {
            ServiceError::Protocol(format!("profile restore failed: {}", error.code()))
        })?;
    let mut preflight: HashMap<String, Preflight> = HashMap::new();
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
        let (response, stop) = handle_connection(
            &mut connection,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            &store,
            &auth_http,
            &mut profiles,
            &mut preflight,
        );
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

/// Check that a profile name is free and the credential store is usable before
/// any browser or device flow starts.
pub fn login_preflight(profile: &str, origin: &str) -> Result<Value, ServiceError> {
    request_with(
        "login_preflight",
        json!({"profile": profile, "origin": origin}),
        false,
    )
}

/// The metadata and credentials handed to the daemon after a verified exchange.
/// The refresh secret is written to the OS credential store, never to the
/// journal; the access token lives in service memory only.
pub struct LoginCompletion<'a> {
    pub profile: &'a str,
    pub origin: &'a str,
    pub issuer: &'a str,
    pub organisation_id: Option<&'a str>,
    pub organisation_name: Option<&'a str>,
    pub account_id: &'a str,
    pub username: Option<&'a str>,
    pub subject: &'a str,
    pub device_id: &'a str,
    pub hostname_label: &'a str,
    pub refresh_secret: &'a str,
    pub access_token: &'a str,
    pub access_expires_at: &'a str,
}

pub fn login_complete(completion: LoginCompletion<'_>) -> Result<Value, ServiceError> {
    let mut account = Map::new();
    account.insert("account_id".into(), json!(completion.account_id));
    if let Some(username) = completion.username {
        account.insert("username".into(), json!(username));
    }
    account.insert("subject".into(), json!(completion.subject));
    let mut device = Map::new();
    device.insert("device_id".into(), json!(completion.device_id));
    device.insert("hostname_label".into(), json!(completion.hostname_label));
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(completion.profile));
    fields.insert("origin".into(), json!(completion.origin));
    fields.insert("issuer".into(), json!(completion.issuer));
    if let Some(organisation_id) = completion.organisation_id {
        fields.insert("organisation_id".into(), json!(organisation_id));
    }
    if let Some(organisation_name) = completion.organisation_name {
        fields.insert("organisation_name".into(), json!(organisation_name));
    }
    fields.insert("account".into(), Value::Object(account));
    fields.insert("device".into(), Value::Object(device));
    fields.insert("refresh_secret".into(), json!(completion.refresh_secret));
    fields.insert("access_token".into(), json!(completion.access_token));
    fields.insert(
        "access_expires_at".into(),
        json!(completion.access_expires_at),
    );
    request_with("login_complete", Value::Object(fields), false)
}

/// Sign out one profile: revoke the grant, delete the stored secret, drop
/// in-memory state and mark the row `logged_out`.
pub fn profile_logout(profile: &str) -> Result<Value, ServiceError> {
    request_with("profile_logout", json!({"profile": profile}), false)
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

const PREFLIGHT_TTL: Duration = Duration::from_secs(600);

/// One successful `login_preflight`, keyed by profile name. The daemon only
/// remembers the normalised origin; no secret is held between connections.
#[derive(Debug)]
struct Preflight {
    origin: String,
    created_at: Instant,
}

/// A preflight authorises one completion for the same normalised origin within
/// the bounded window. An expired entry is dropped so it cannot authorise a
/// later login.
fn preflight_allows(
    preflight: &mut HashMap<String, Preflight>,
    profile: &str,
    origin: &str,
) -> bool {
    let now = Instant::now();
    let expired = preflight
        .get(profile)
        .is_some_and(|entry| now.duration_since(entry.created_at) > PREFLIGHT_TTL);
    if expired {
        preflight.remove(profile);
    }
    preflight
        .get(profile)
        .is_some_and(|entry| entry.origin == origin)
}

struct LoginAccount {
    account_id: String,
    username: Option<String>,
    subject: String,
}

struct LoginDevice {
    device_id: String,
    hostname_label: String,
}

#[allow(clippy::too_many_arguments)] // The injected runtime state is passed explicitly; grouping hides the daemon wiring.
fn handle_connection(
    connection: &mut Connection,
    journal: &mut Journal,
    lifecycle: &mut Lifecycle,
    sessions: &mut Sessions,
    store: &dyn CredentialStore,
    auth_http: &dyn AuthHttp,
    profiles: &mut ProfileRuntime,
    preflight: &mut HashMap<String, Preflight>,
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
    let (response, stop) = dispatch(
        &value, journal, lifecycle, sessions, store, auth_http, profiles, preflight,
    );
    (limit_response(response), stop)
}

#[allow(clippy::too_many_arguments)] // Mirrors handle_connection; the injected state is explicit.
fn dispatch(
    value: &Value,
    journal: &mut Journal,
    lifecycle: &mut Lifecycle,
    sessions: &mut Sessions,
    store: &dyn CredentialStore,
    auth_http: &dyn AuthHttp,
    profiles: &mut ProfileRuntime,
    preflight: &mut HashMap<String, Preflight>,
) -> (Envelope, bool) {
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

    match command {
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
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "binding_id",
                        "ttl_seconds",
                    ],
                )?;
                let binding_id = field(value, "binding_id")?;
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
                reject_fields(value, &["version", "request_id", "command", "session_id"])?;
                let session_id = field(value, "session_id")?;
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
                reject_fields(value, &["version", "request_id", "command"])?;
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
                let channel = field(value, "channel")?;
                let agent = field(value, "agent")?;
                bindings::create_channel(journal.connection_mut(), channel, agent)
            })();
            (command_result(request_id, result), false)
        }
        "channel_start" => {
            let result = field(value, "channel").and_then(|channel| {
                bindings::set_channel_state(journal.connection(), channel, "running")
            });
            (command_result(request_id, result), false)
        }
        "channel_stop" => {
            let result = field(value, "channel").and_then(|channel| {
                bindings::set_channel_state(journal.connection(), channel, "stopped")
            });
            (command_result(request_id, result), false)
        }
        "bind" => {
            let result = (|| {
                let path = field(value, "path")?;
                let channel = field(value, "channel")?;
                let agent = field(value, "agent")?;
                bindings::bind_path(journal.connection_mut(), path, channel, agent)
            })();
            (command_result(request_id, result), false)
        }
        "login_preflight" => {
            let result = (|| {
                reject_fields(
                    value,
                    &["version", "request_id", "command", "profile", "origin"],
                )?;
                let profile = field(value, "profile")?;
                if !client::validate_profile_name(profile) {
                    return Err(ClientError::InvalidProfile.to_error_body());
                }
                let origin = client::validate_origin(field(value, "origin")?)
                    .map_err(ClientError::to_error_body)?;

                let existing = profiles::find_by_name(journal.connection(), profile)
                    .map_err(profile_error_body)?;
                if existing
                    .as_ref()
                    .is_some_and(|row| row.desired_state == profiles::SIGNED_IN)
                {
                    return Err(ClientError::ProfileExists.to_error_body());
                }
                // Offer the previous device only for the same origin. The
                // server still decides whether to reuse it or create a new one.
                let previous_device_id = existing
                    .as_ref()
                    .filter(|row| row.origin == origin)
                    .and_then(|row| row.device_id.clone());

                if store.status() != StoreStatus::Available {
                    return Err(ClientError::CredentialStoreUnavailable.to_error_body());
                }

                let now = Instant::now();
                preflight.retain(|_, entry| now.duration_since(entry.created_at) <= PREFLIGHT_TTL);
                preflight.insert(
                    profile.to_owned(),
                    Preflight {
                        origin: origin.clone(),
                        created_at: now,
                    },
                );
                let mut data = json!({
                    "profile": profile,
                    "origin": origin,
                    "ready": true,
                });
                if let Some(device_id) = previous_device_id {
                    data["device_id"] = json!(device_id);
                }
                Ok(data)
            })();
            (command_result(request_id, result), false)
        }
        "login_complete" => {
            let result = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "profile",
                        "origin",
                        "issuer",
                        "organisation_id",
                        "organisation_name",
                        "account",
                        "device",
                        "refresh_secret",
                        "access_token",
                        "access_expires_at",
                    ],
                )?;
                let profile = field(value, "profile")?;
                if !client::validate_profile_name(profile) {
                    return Err(ClientError::InvalidProfile.to_error_body());
                }
                let origin = client::validate_origin(field(value, "origin")?)
                    .map_err(ClientError::to_error_body)?;
                let preflight_ok = preflight_allows(preflight, profile, &origin);
                if !preflight_ok {
                    return Err(invalid_request());
                }
                let issuer = client::validate_issuer(field(value, "issuer")?)
                    .map_err(ClientError::to_error_body)?;
                let organisation_id = optional_uuid(value, "organisation_id")?;
                let organisation_name = optional_text(value, "organisation_name", 128)?;
                if organisation_name.is_some() != organisation_id.is_some() {
                    return Err(invalid_request());
                }
                let account = parse_login_account(value)?;
                let device = parse_login_device(value)?;
                let refresh_secret = field(value, "refresh_secret")?;
                if !crate::server::auth::tokens::is_well_formed(
                    refresh_secret,
                    crate::server::auth::tokens::REFRESH_TOKEN_PREFIX,
                ) {
                    return Err(invalid_request());
                }
                let access_token = field(value, "access_token")?;
                if !crate::server::auth::tokens::is_well_formed(
                    access_token,
                    crate::server::auth::tokens::ACCESS_TOKEN_PREFIX,
                ) {
                    return Err(invalid_request());
                }
                let access_expires_at = field(value, "access_expires_at")?.to_owned();
                if access_expires_at.is_empty()
                    || access_expires_at.len() > 64
                    || access_expires_at.chars().any(char::is_control)
                {
                    return Err(invalid_request());
                }

                // Reuse the row's profile id when a signed-out profile is
                // signing in again, so `credential_ref = postquay/<profile_id>`
                // stays true and the old keyring entry is overwritten rather
                // than orphaned under a second reference.
                let profile_id = match profiles::find_by_name(journal.connection(), profile)
                    .map_err(profile_error_body)?
                {
                    Some(row) if row.desired_state == profiles::SIGNED_IN => {
                        return Err(ClientError::ProfileExists.to_error_body());
                    }
                    Some(row) => row.profile_id,
                    None => Uuid::new_v4().to_string(),
                };
                let reference = credential_ref(&profile_id);
                if store.store(&reference, refresh_secret).is_err() {
                    // The exchange already happened; revoke it so a credential
                    // we cannot store does not linger server-side. If revocation
                    // also fails, say so rather than implying the grant is gone.
                    let revoked = matches!(
                        auth_http.logout(&origin, refresh_secret),
                        Ok(()) | Err(ClientError::InvalidToken)
                    );
                    return Err(if revoked {
                        ClientError::CredentialStoreUnavailable.to_error_body()
                    } else {
                        ErrorBody::new(
                            "credential_store_unavailable",
                            false,
                            "The OS credential store is unavailable and the server grant could not be revoked; sign in again after fixing the store.",
                        )
                    });
                }
                let new_profile = profiles::NewProfile {
                    profile_id: &profile_id,
                    name: profile,
                    origin: &origin,
                    organisation_id: organisation_id.as_deref(),
                    organisation_name: organisation_name.as_deref(),
                    subject: Some(&account.subject),
                    account_id: &account.account_id,
                    device_id: &device.device_id,
                    credential_ref: &reference,
                    now: SystemTime::now(),
                };
                let row = match profiles::upsert_signed_in(journal.connection_mut(), &new_profile) {
                    Ok(row) => row,
                    Err(error) => {
                        let _ = store.delete(&reference);
                        let _ = auth_http.logout(&origin, refresh_secret);
                        return Err(profile_error_body(error));
                    }
                };
                profiles.insert(RuntimeProfile {
                    profile_id: row.profile_id.clone(),
                    name: row.name.clone(),
                    origin: row.origin.clone(),
                    organisation_id: row.organisation_id.clone(),
                    organisation_name: row.organisation_name.clone(),
                    access_token: Some(Zeroizing::new(access_token.to_owned())),
                    access_expires_at: Some(access_expires_at),
                    refresh_present: true,
                });
                preflight.remove(profile);
                Ok(json!({
                    "profile": row.name,
                    "profile_id": row.profile_id,
                    "origin": row.origin,
                    "issuer": issuer,
                    "account": {
                        "account_id": row.account_id,
                        "username": account.username,
                        "subject": row.subject,
                    },
                    "device": {
                        "device_id": row.device_id,
                        "hostname_label": device.hostname_label,
                    },
                    "organisation_id": row.organisation_id,
                    "organisation_name": row.organisation_name,
                    "observed_state": row.observed_state,
                }))
            })();
            (command_result(request_id, result), false)
        }
        "profile_logout" => {
            let result = (|| {
                reject_fields(value, &["version", "request_id", "command", "profile"])?;
                let profile = field(value, "profile")?;
                if !client::validate_profile_name(profile) {
                    return Err(ClientError::InvalidProfile.to_error_body());
                }
                let row = profiles::find_by_name(journal.connection(), profile)
                    .map_err(profile_error_body)?
                    .ok_or_else(|| ClientError::InvalidProfile.to_error_body())?;
                if row.desired_state != profiles::SIGNED_IN {
                    return Ok(json!({
                        "profile": row.name,
                        "logged_out": true,
                        "state": profiles::LOGGED_OUT,
                    }));
                }

                let reference = row.credential_ref.clone().unwrap_or_default();
                match store.load(&reference) {
                    Ok(secret) => {
                        match auth_http.logout(&row.origin, &secret) {
                            Ok(()) | Err(ClientError::InvalidToken) => {}
                            Err(ClientError::ServiceUnavailable) => {
                                return Err(ClientError::ServiceUnavailable.to_error_body());
                            }
                            Err(error) => return Err(error.to_error_body()),
                        }
                        if store.delete(&reference).is_err() {
                            return Err(ClientError::CredentialStoreUnavailable.to_error_body());
                        }
                    }
                    Err(CredentialError::NotFound) => {}
                    Err(CredentialError::Unavailable) => {
                        return Err(ClientError::CredentialStoreUnavailable.to_error_body());
                    }
                }

                profiles::set_observed(
                    journal.connection(),
                    &row.profile_id,
                    profiles::SIGNED_OUT,
                    profiles::LOGGED_OUT,
                    None,
                    SystemTime::now(),
                )
                .map_err(profile_error_body)?;
                profiles.remove_by_name(profile);
                Ok(json!({
                    "profile": row.name,
                    "logged_out": true,
                    "state": profiles::LOGGED_OUT,
                }))
            })();
            (command_result(request_id, result), false)
        }
        "context" => {
            let result = (|| {
                reject_fields(value, &["version", "request_id", "command", "session"])?;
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
                    value,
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
                let data = messages::send(journal.connection_mut(), &context, &payload(value))?;
                Ok((context_with_session(&context, &grant), data))
            })();
            context_command(request_id, result)
        }
        "reply" => {
            let result = (|| {
                reject_fields(
                    value,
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
                let data = messages::reply(journal.connection_mut(), &context, &payload(value))?;
                Ok((context_with_session(&context, &grant), data))
            })();
            context_command(request_id, result)
        }
        "inbox" => {
            let result = (|| {
                reject_fields(value, &["version", "request_id", "command", "session"])?;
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
                    value,
                    &["version", "request_id", "command", "session", "thread_id"],
                )?;
                let thread_id = field(value, "thread_id")?;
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
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "session",
                        "operation_id",
                    ],
                )?;
                let operation_id = field(value, "operation_id")?;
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
    }
}

fn profile_error_body(error: profiles::ProfileError) -> ErrorBody {
    ErrorBody::new(error.code(), false, error.description())
}

fn optional_uuid(value: &Value, name: &str) -> Result<Option<String>, ErrorBody> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Uuid::parse_str(text)
            .map(|_| Some(text.clone()))
            .map_err(|_| invalid_request()),
        Some(_) => Err(invalid_request()),
    }
}

fn optional_text(value: &Value, name: &str, maximum: usize) -> Result<Option<String>, ErrorBody> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty()
                || trimmed.len() > maximum
                || trimmed.chars().any(char::is_control)
            {
                return Err(invalid_request());
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(invalid_request()),
    }
}

fn parse_login_account(value: &Value) -> Result<LoginAccount, ErrorBody> {
    let account = value
        .get("account")
        .and_then(Value::as_object)
        .ok_or_else(invalid_request)?;
    if account
        .keys()
        .any(|key| !matches!(key.as_str(), "account_id" | "username" | "subject"))
    {
        return Err(invalid_request());
    }
    let account_id = account
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|text| Uuid::parse_str(text).is_ok())
        .ok_or_else(invalid_request)?
        .to_owned();
    let username = match account.get("username") {
        None | Some(Value::Null) => None,
        Some(Value::String(text))
            if !text.is_empty() && text.len() <= 256 && !text.chars().any(char::is_control) =>
        {
            Some(text.clone())
        }
        Some(_) => return Err(invalid_request()),
    };
    let subject = account
        .get("subject")
        .and_then(Value::as_str)
        .filter(|text| {
            !text.trim().is_empty() && text.len() <= 256 && !text.chars().any(char::is_control)
        })
        .ok_or_else(invalid_request)?
        .to_owned();
    Ok(LoginAccount {
        account_id,
        username,
        subject,
    })
}

fn parse_login_device(value: &Value) -> Result<LoginDevice, ErrorBody> {
    let device = value
        .get("device")
        .and_then(Value::as_object)
        .ok_or_else(invalid_request)?;
    if device
        .keys()
        .any(|key| !matches!(key.as_str(), "device_id" | "hostname_label"))
    {
        return Err(invalid_request());
    }
    let device_id = device
        .get("device_id")
        .and_then(Value::as_str)
        .filter(|text| Uuid::parse_str(text).is_ok())
        .ok_or_else(invalid_request)?
        .to_owned();
    let hostname_label = device
        .get("hostname_label")
        .and_then(Value::as_str)
        .filter(|text| {
            !text.trim().is_empty() && text.len() <= 128 && !text.chars().any(char::is_control)
        })
        .ok_or_else(invalid_request)?
        .to_owned();
    Ok(LoginDevice {
        device_id,
        hostname_label,
    })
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
    use crate::client::credential::MemoryStore;
    use crate::profiles::NewProfile;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct RecordingAuthHttp {
        calls: AtomicUsize,
        fail: bool,
    }

    impl RecordingAuthHttp {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl AuthHttp for RecordingAuthHttp {
        fn logout(&self, _origin: &str, _refresh_secret: &str) -> Result<(), ClientError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err(ClientError::ServiceUnavailable)
            } else {
                Ok(())
            }
        }
    }

    fn request(command: &str) -> Value {
        json!({
            "version": PROTOCOL_VERSION,
            "request_id": crate::domain::request_id(),
            "command": command,
        })
    }

    #[test]
    fn a_locked_store_fails_closed_for_login_and_logout_without_plaintext() {
        let mut journal = Journal::open_in_memory().expect("journal");
        let directory = tempfile::tempdir().expect("state dir");
        let mut lifecycle = Lifecycle::load(directory.path()).expect("lifecycle");
        let mut sessions = Sessions::default();
        let store = MemoryStore::new();
        let auth_http = RecordingAuthHttp::default();
        let mut runtime = ProfileRuntime::empty();
        let mut preflight = HashMap::new();

        let mut preflight_request = request("login_preflight");
        preflight_request["profile"] = json!("engineering");
        preflight_request["origin"] = json!("https://comms.example.test");

        store.lock();
        let (response, _) = dispatch(
            &preflight_request,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            &store,
            &auth_http,
            &mut runtime,
            &mut preflight,
        );
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("credential_store_unavailable")
        );
        assert!(preflight.is_empty(), "a locked store records no preflight");

        store.unlock();
        let (response, _) = dispatch(
            &preflight_request,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            &store,
            &auth_http,
            &mut runtime,
            &mut preflight,
        );
        assert!(response.error.is_none(), "{response:?}");
        assert!(preflight.contains_key("engineering"));

        let mut completion = request("login_complete");
        completion["profile"] = json!("engineering");
        completion["origin"] = json!("https://comms.example.test");
        completion["issuer"] = json!("https://id.example.test");
        completion["account"] = json!({
            "account_id": "00000000-0000-4000-8000-000000000001",
            "username": "synthetic-user",
            "subject": "subject-1",
        });
        completion["device"] = json!({
            "device_id": "00000000-0000-4000-8000-000000000002",
            "hostname_label": "synthetic-host",
        });
        completion["refresh_secret"] = json!("pqr_SYNTHETICREFRESH");
        completion["access_token"] = json!("pqa_SYNTHETICACCESS");
        completion["access_expires_at"] = json!("2026-01-01T00:15:00Z");

        store.lock();
        let (response, _) = dispatch(
            &completion,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            &store,
            &auth_http,
            &mut runtime,
            &mut preflight,
        );
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("credential_store_unavailable")
        );
        assert_eq!(
            auth_http.calls(),
            1,
            "the daemon revokes the exchange it could not store"
        );
        assert!(runtime.is_empty());
        assert!(
            crate::profiles::find_by_name(journal.connection(), "engineering")
                .expect("lookup")
                .is_none()
        );
        assert!(store.is_empty());

        // If the compensating logout also fails, say so instead of implying
        // the server grant was revoked.
        let failing_auth_http = RecordingAuthHttp {
            calls: AtomicUsize::new(0),
            fail: true,
        };
        let (response, _) = dispatch(
            &completion,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            &store,
            &failing_auth_http,
            &mut runtime,
            &mut preflight,
        );
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("credential_store_unavailable")
        );
        assert!(
            response
                .error
                .as_ref()
                .is_some_and(|error| error.description.contains("could not be revoked")),
            "the failure must be reported honestly"
        );
        assert_eq!(failing_auth_http.calls(), 1);

        // A signed-in row whose secret cannot be read fails logout closed and
        // keeps both the row and the stored secret.
        store.unlock();
        let row = crate::profiles::upsert_signed_in(
            journal.connection_mut(),
            &NewProfile {
                profile_id: "00000000-0000-4000-8000-000000000003",
                name: "engineering",
                origin: "https://comms.example.test",
                organisation_id: None,
                organisation_name: None,
                subject: Some("subject-1"),
                account_id: "00000000-0000-4000-8000-000000000001",
                device_id: "00000000-0000-4000-8000-000000000002",
                credential_ref: "postquay/00000000-0000-4000-8000-000000000003",
                now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            },
        )
        .expect("signed-in profile");
        store
            .store(
                row.credential_ref.as_deref().expect("reference"),
                "pqr_STORED",
            )
            .expect("store secret");
        runtime.insert(RuntimeProfile {
            profile_id: row.profile_id.clone(),
            name: row.name.clone(),
            origin: row.origin.clone(),
            organisation_id: row.organisation_id.clone(),
            organisation_name: row.organisation_name.clone(),
            access_token: None,
            access_expires_at: None,
            refresh_present: true,
        });

        store.lock();
        let mut logout_request = request("profile_logout");
        logout_request["profile"] = json!("engineering");
        let (response, _) = dispatch(
            &logout_request,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            &store,
            &auth_http,
            &mut runtime,
            &mut preflight,
        );
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("credential_store_unavailable")
        );
        assert_eq!(auth_http.calls(), 1, "logout never reaches the server");
        let row = crate::profiles::find_by_name(journal.connection(), "engineering")
            .expect("lookup")
            .expect("row");
        assert_eq!(row.desired_state, crate::profiles::SIGNED_IN);
        assert_eq!(row.observed_state, crate::profiles::CONNECTED);
        assert!(runtime.by_name("engineering").is_some());

        store.unlock();
        assert_eq!(
            &*store
                .load(row.credential_ref.as_deref().expect("reference"))
                .expect("stored secret"),
            "pqr_STORED"
        );
    }

    #[test]
    fn login_preflight_offers_the_previous_device_only_for_the_same_origin() {
        let mut journal = Journal::open_in_memory().expect("journal");
        let directory = tempfile::tempdir().expect("state dir");
        let mut lifecycle = Lifecycle::load(directory.path()).expect("lifecycle");
        let mut sessions = Sessions::default();
        let store = MemoryStore::new();
        let auth_http = RecordingAuthHttp::default();
        let mut runtime = ProfileRuntime::empty();
        let mut preflight = HashMap::new();

        let origin = "https://comms.example.test";
        let other = "https://other.example.test";
        let mut first = request("login_preflight");
        first["profile"] = json!("engineering");
        first["origin"] = json!(origin);
        let (response, _) = dispatch(
            &first,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            &store,
            &auth_http,
            &mut runtime,
            &mut preflight,
        );
        assert!(response.error.is_none(), "{response:?}");
        let data = response.data.expect("data");
        assert!(
            data.get("device_id").is_none(),
            "a new profile has no previous device"
        );

        let completion = |subject: &str| {
            let mut value = request("login_complete");
            value["profile"] = json!("engineering");
            value["origin"] = json!(origin);
            value["issuer"] = json!("https://id.example.test");
            value["account"] = json!({
                "account_id": "00000000-0000-4000-8000-000000000001",
                "username": "synthetic-user",
                "subject": subject,
            });
            value["device"] = json!({
                "device_id": "00000000-0000-4000-8000-000000000002",
                "hostname_label": "synthetic-host",
            });
            value["refresh_secret"] = json!("pqr_SYNTHETICREFRESH");
            value["access_token"] = json!("pqa_SYNTHETICACCESS");
            value["access_expires_at"] = json!("2026-01-01T00:15:00Z");
            value
        };
        let (response, _) = dispatch(
            &completion("subject-1"),
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            &store,
            &auth_http,
            &mut runtime,
            &mut preflight,
        );
        assert!(response.error.is_none(), "{response:?}");
        let row = profiles::find_by_name(journal.connection(), "engineering")
            .expect("lookup")
            .expect("row");
        assert_eq!(row.subject.as_deref(), Some("subject-1"));
        assert_eq!(
            row.device_id.as_deref(),
            Some("00000000-0000-4000-8000-000000000002")
        );

        // Sign out: the row keeps its device id and origin.
        let mut logout = request("profile_logout");
        logout["profile"] = json!("engineering");
        let (response, _) = dispatch(
            &logout,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            &store,
            &auth_http,
            &mut runtime,
            &mut preflight,
        );
        assert!(response.error.is_none(), "{response:?}");

        let mut again = request("login_preflight");
        again["profile"] = json!("engineering");
        again["origin"] = json!(origin);
        let (response, _) = dispatch(
            &again,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            &store,
            &auth_http,
            &mut runtime,
            &mut preflight,
        );
        assert!(response.error.is_none(), "{response:?}");
        let data = response.data.expect("data");
        assert_eq!(
            data["device_id"].as_str(),
            Some("00000000-0000-4000-8000-000000000002"),
            "a signed-out profile at the same origin offers its previous device"
        );

        // A different origin never receives the old device id.
        let mut cross = request("login_preflight");
        cross["profile"] = json!("engineering");
        cross["origin"] = json!(other);
        let (response, _) = dispatch(
            &cross,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            &store,
            &auth_http,
            &mut runtime,
            &mut preflight,
        );
        assert!(response.error.is_none(), "{response:?}");
        let data = response.data.expect("data");
        assert!(
            data.get("device_id").is_none(),
            "never present a device across origins"
        );
    }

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
    fn a_preflight_only_authorises_its_origin_within_the_window() {
        let mut preflight = HashMap::new();
        preflight.insert(
            "engineering".to_owned(),
            Preflight {
                origin: "https://comms.example.test".to_owned(),
                created_at: Instant::now(),
            },
        );
        assert!(preflight_allows(
            &mut preflight,
            "engineering",
            "https://comms.example.test"
        ));
        assert!(!preflight_allows(
            &mut preflight,
            "engineering",
            "https://other.example.test"
        ));

        preflight.insert(
            "engineering".to_owned(),
            Preflight {
                origin: "https://comms.example.test".to_owned(),
                created_at: Instant::now() - PREFLIGHT_TTL - Duration::from_secs(1),
            },
        );
        assert!(
            !preflight_allows(&mut preflight, "engineering", "https://comms.example.test"),
            "an expired preflight must not authorise a login"
        );
        assert!(preflight.is_empty(), "the expired entry is dropped");
        assert!(!preflight_allows(
            &mut preflight,
            "missing",
            "https://comms.example.test"
        ));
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
