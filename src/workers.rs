//! One std worker thread per signed-in profile.
//!
//! A worker owns every remote network call for its profile: token refresh,
//! channel creation, join preview and redeem, reconciliation, roster reads and
//! logout. It never opens the journal and writes no file. Results travel back to
//! the service thread over a std `mpsc` channel; the service thread remains the
//! only journal writer and persists the observed profile state. A panic inside a
//! job is contained with `catch_unwind`, reported as `Panicked`, and pauses only
//! that profile. Other profiles and local channels keep running.
//!
//! The workers are rebuilt at every service start. Access tokens live only in
//! worker memory; refresh secrets stay in the injected `CredentialStore` and are
//! rotated in place. No token, invitation secret or response body is logged.

use crate::client::credential::{CredentialError, CredentialStore};
use crate::client::http::{AuthHttp, HttpResponse, RemoteApi};
use crate::client::{self, ClientError};
use crate::profiles::{ProfileRow, RuntimeProfile};
use serde_json::Value;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, SystemTime};
use zeroize::Zeroizing;

/// How long the service waits between checks for worker results. The accept
/// loop also waits at most this long for a new local connection, so local
/// requests stay responsive while a remote call is in flight.
pub const WORKER_POLL: Duration = Duration::from_millis(10);

/// Upper bound for one deferred remote command. A worker can spend one HTTP
/// timeout on the call plus one refresh round trip; a client that already gave
/// up is answered into a closed socket, which is harmless.
pub const WORKER_RESULT_TIMEOUT: Duration = Duration::from_secs(75);

/// The non-secret metadata a worker needs. It is copied from the journal row by
/// the service thread; a worker never reads the journal itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerIdentity {
    pub profile_id: String,
    pub name: String,
    pub origin: String,
    pub organisation_id: Option<String>,
    pub account_id: Option<String>,
    pub credential_ref: Option<String>,
}

impl WorkerIdentity {
    pub fn from_row(row: &ProfileRow) -> Self {
        Self {
            profile_id: row.profile_id.clone(),
            name: row.name.clone(),
            origin: row.origin.clone(),
            organisation_id: row.organisation_id.clone(),
            account_id: row.account_id.clone(),
            credential_ref: row.credential_ref.clone(),
        }
    }

    pub fn from_runtime(profile: &RuntimeProfile) -> Self {
        Self {
            profile_id: profile.profile_id.clone(),
            name: profile.name.clone(),
            origin: profile.origin.clone(),
            organisation_id: profile.organisation_id.clone(),
            account_id: profile.account_id.clone(),
            credential_ref: profile.credential_ref.clone(),
        }
    }
}

/// One provisioning row replayed from the journal by the service thread. The
/// operation ID and body are passed through unchanged so a crash between the
/// local insert and the server response stays idempotent.
#[derive(Debug, Clone)]
pub struct ReplayRequest {
    pub channel_id: String,
    pub body: Value,
}

/// Work handed to one profile worker.
#[derive(Debug)]
pub enum WorkerRequest {
    CreateChannel {
        body: Value,
    },
    JoinPreview {
        invite_id: String,
        secret: Zeroizing<String>,
    },
    Join {
        invite_id: String,
        secret: Zeroizing<String>,
        expected_organisation: Option<String>,
    },
    Reconcile {
        full: bool,
        replay: Vec<ReplayRequest>,
        known_remote_ids: Vec<String>,
    },
    FetchRoster {
        channel_id: String,
    },
    RenameAgent {
        channel_id: String,
        agent_id: String,
        body: Value,
    },
    AssignAgent {
        channel_id: String,
        agent_id: String,
        body: Value,
    },
    PatchDevice {
        device_id: String,
        body: Value,
    },
    Logout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCreated {
    pub channel_id: String,
    pub agent_id: String,
    pub agent_name: String,
    pub generation: i64,
    pub visible_from_seq: i64,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePreview {
    pub origin: String,
    pub org_id: String,
    pub org_name: String,
    pub channel_id: String,
    pub channel_name: String,
    pub display_name: Option<String>,
    pub inviter_account_id: Option<String>,
    pub offered_agent: Option<String>,
    pub history_policy: Option<String>,
    pub visible_from_seq: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMembership {
    pub channel_id: String,
    pub name: String,
    pub agent_id: String,
    pub agent_name: String,
    pub generation: i64,
    pub visible_from_seq: i64,
    pub history_policy: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayOutcome {
    Created {
        channel_id: String,
        remote: RemoteCreated,
    },
    Conflict {
        channel_id: String,
    },
    Failed {
        channel_id: String,
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteChannelSummary {
    pub remote_channel_id: String,
    pub name: String,
    pub generation: i64,
    pub visible_from_seq: i64,
    /// The profile already has a local row for this remote channel.
    pub known: bool,
    /// The profile's own membership, when the channel is not known locally.
    pub agent: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub replay: Vec<ReplayOutcome>,
    pub channels: Vec<RemoteChannelSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerOutcome {
    Created(RemoteCreated),
    Preview(RemotePreview),
    Joined(RemoteMembership),
    Reconciled(ReconcileOutcome),
    Roster(Value),
    Renamed(Value),
    Assigned(Value),
    DevicePatched(Value),
    LoggedOut,
    Failed(WorkerFailure),
    Panicked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerFailure {
    /// A transport failure; retryable.
    Unavailable,
    /// The server rejected the credential after a refresh attempt.
    ReauthRequired,
    /// The credential store is locked or unavailable.
    Locked,
    /// No refresh secret is stored for the profile.
    MissingSecret,
    /// A server error code, mapped by the service to the documented exit code.
    Remote(String),
    /// The server response could not be parsed.
    InvalidResponse,
    /// The invitation belongs to another organisation than the profile.
    OrgMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerStatus {
    Connected,
    Offline { error: String },
    ReauthRequired { error: String },
    Locked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerReport {
    pub outcome: WorkerOutcome,
    pub status: WorkerStatus,
    pub last_sync: Option<String>,
}

impl WorkerReport {
    fn failed(failure: WorkerFailure) -> Self {
        let status = status_for(&failure);
        Self {
            outcome: WorkerOutcome::Failed(failure),
            status,
            last_sync: None,
        }
    }

    fn panicked() -> Self {
        Self {
            outcome: WorkerOutcome::Panicked,
            status: WorkerStatus::ReauthRequired {
                error: "worker_panic".to_owned(),
            },
            last_sync: None,
        }
    }
}

fn status_for(failure: &WorkerFailure) -> WorkerStatus {
    match failure {
        WorkerFailure::Unavailable => WorkerStatus::Offline {
            error: "remote_unavailable".to_owned(),
        },
        WorkerFailure::ReauthRequired => WorkerStatus::ReauthRequired {
            error: "invalid_token".to_owned(),
        },
        WorkerFailure::MissingSecret => WorkerStatus::ReauthRequired {
            error: "credential_not_found".to_owned(),
        },
        WorkerFailure::Locked => WorkerStatus::Locked,
        WorkerFailure::Remote(_) | WorkerFailure::InvalidResponse | WorkerFailure::OrgMismatch => {
            WorkerStatus::Connected
        }
    }
}

struct TokenCache {
    access_token: Option<Zeroizing<String>>,
}

/// A worker thread and the channel used to hand it work.
struct WorkerHandle {
    identity: WorkerIdentity,
    sender: Sender<WorkerJob>,
}

struct WorkerJob {
    request: WorkerRequest,
    reply: Sender<WorkerReport>,
}

/// One worker per signed-in profile. The registry lives on the service thread.
pub struct WorkerRegistry {
    store: Arc<dyn CredentialStore>,
    auth_http: Arc<dyn AuthHttp>,
    remote: Arc<dyn RemoteApi>,
    workers: HashMap<String, WorkerHandle>,
}

impl WorkerRegistry {
    pub fn new(
        store: Arc<dyn CredentialStore>,
        auth_http: Arc<dyn AuthHttp>,
        remote: Arc<dyn RemoteApi>,
    ) -> Self {
        Self {
            store,
            auth_http,
            remote,
            workers: HashMap::new(),
        }
    }

    /// Start the profile's worker if it is not running. `initial_token` is the
    /// short-lived access token from a fresh login; restored profiles start
    /// without one and refresh on the first job. Returns false when the thread
    /// could not be started.
    pub fn ensure(&mut self, identity: WorkerIdentity, initial_token: Option<String>) -> bool {
        if self.workers.contains_key(&identity.profile_id) {
            return true;
        }
        let (sender, receiver) = mpsc::channel::<WorkerJob>();
        let store = Arc::clone(&self.store);
        let auth_http = Arc::clone(&self.auth_http);
        let remote = Arc::clone(&self.remote);
        let worker_identity = identity.clone();
        let name = identity.name.clone();
        let spawned = thread::Builder::new()
            .name(format!("postquay-profile-{name}"))
            .spawn(move || {
                run_worker(
                    worker_identity,
                    store,
                    auth_http,
                    remote,
                    initial_token.map(Zeroizing::new),
                    receiver,
                );
            });
        if spawned.is_err() {
            return false;
        }
        self.workers.insert(
            identity.profile_id.clone(),
            WorkerHandle { identity, sender },
        );
        true
    }

    /// Hand one request to the profile's worker and return the reply receiver.
    /// A worker that died outside the per-job panic guard is replaced once.
    pub fn submit(
        &mut self,
        profile_id: &str,
        request: WorkerRequest,
    ) -> Option<Receiver<WorkerReport>> {
        let (reply, receiver) = mpsc::channel();
        let job = WorkerJob { request, reply };
        let identity = self.workers.get(profile_id)?.identity.clone();
        match self.workers.get(profile_id)?.sender.send(job) {
            Ok(()) => Some(receiver),
            Err(mpsc::SendError(job)) => {
                // The thread exited outside the panic guard. Replace it and
                // retry once; the job keeps its persisted operation ID.
                self.workers.remove(profile_id);
                if !self.ensure(identity, None) {
                    return None;
                }
                self.workers.get(profile_id)?.sender.send(job).ok()?;
                Some(receiver)
            }
        }
    }

    /// Stop one profile's worker. The current network call, if any, finishes
    /// before the thread exits; the caller never blocks on it.
    pub fn stop(&mut self, profile_id: &str) {
        self.workers.remove(profile_id);
    }

    pub fn stop_all(&mut self) {
        self.workers.clear();
    }

    #[cfg(test)]
    pub fn is_running(&self, profile_id: &str) -> bool {
        self.workers.contains_key(profile_id)
    }
}

fn run_worker(
    identity: WorkerIdentity,
    store: Arc<dyn CredentialStore>,
    auth_http: Arc<dyn AuthHttp>,
    remote: Arc<dyn RemoteApi>,
    initial_token: Option<Zeroizing<String>>,
    receiver: Receiver<WorkerJob>,
) {
    let mut cache = TokenCache {
        access_token: initial_token,
    };
    while let Ok(job) = receiver.recv() {
        let WorkerJob { request, reply } = job;
        let report = match catch_unwind(AssertUnwindSafe(|| {
            run_job(
                &mut cache,
                &identity,
                store.as_ref(),
                auth_http.as_ref(),
                remote.as_ref(),
                request,
            )
        })) {
            Ok(report) => report,
            Err(_) => WorkerReport::panicked(),
        };
        let _ = reply.send(report);
    }
}

fn run_job(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    auth_http: &dyn AuthHttp,
    remote: &dyn RemoteApi,
    request: WorkerRequest,
) -> WorkerReport {
    match request {
        WorkerRequest::CreateChannel { body } => {
            match create_channel(cache, identity, store, remote, &body) {
                Ok(created) => WorkerReport {
                    outcome: WorkerOutcome::Created(created),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::JoinPreview { invite_id, secret } => {
            match join_preview(cache, identity, store, remote, &invite_id, secret.as_str()) {
                Ok(preview) => WorkerReport {
                    outcome: WorkerOutcome::Preview(preview),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::Join {
            invite_id,
            secret,
            expected_organisation,
        } => match join(
            cache,
            identity,
            store,
            remote,
            &invite_id,
            secret.as_str(),
            expected_organisation.as_deref(),
        ) {
            Ok(membership) => WorkerReport {
                outcome: WorkerOutcome::Joined(membership),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::FetchRoster { channel_id } => {
            match fetch_roster(cache, identity, store, remote, &channel_id) {
                Ok(value) => WorkerReport {
                    outcome: WorkerOutcome::Roster(value),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::RenameAgent {
            channel_id,
            agent_id,
            body,
        } => match remote_body(cache, identity, store, remote, |token| {
            remote.rename_agent(&identity.origin, token, &channel_id, &agent_id, &body)
        }) {
            Ok(value) => WorkerReport {
                outcome: WorkerOutcome::Renamed(value),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::AssignAgent {
            channel_id,
            agent_id,
            body,
        } => match remote_body(cache, identity, store, remote, |token| {
            remote.assign_agent(&identity.origin, token, &channel_id, &agent_id, &body)
        }) {
            Ok(value) => WorkerReport {
                outcome: WorkerOutcome::Assigned(value),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::PatchDevice { device_id, body } => {
            match remote_body(cache, identity, store, remote, |token| {
                remote.patch_device(&identity.origin, token, &device_id, &body)
            }) {
                Ok(value) => WorkerReport {
                    outcome: WorkerOutcome::DevicePatched(value),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::Reconcile {
            full,
            replay,
            known_remote_ids,
        } => match reconcile(
            cache,
            identity,
            store,
            remote,
            full,
            &replay,
            &known_remote_ids,
        ) {
            Ok(outcome) => WorkerReport {
                outcome: WorkerOutcome::Reconciled(outcome),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::Logout => match logout(identity, store, auth_http) {
            Ok(()) => WorkerReport {
                outcome: WorkerOutcome::LoggedOut,
                status: WorkerStatus::Offline {
                    error: "logged_out".to_owned(),
                },
                last_sync: None,
            },
            Err(failure) => WorkerReport::failed(failure),
        },
    }
}

fn now_text() -> String {
    crate::server::events::rfc3339_utc(SystemTime::now())
}

/// Return the cached access token, or refresh it from the injected credential
/// store. The rotated refresh secret is written back before the token is used.
fn acquire_token(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
) -> Result<String, WorkerFailure> {
    if let Some(token) = &cache.access_token {
        return Ok(token.to_string());
    }
    refresh(cache, identity, store, remote)
}

fn refresh(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
) -> Result<String, WorkerFailure> {
    cache.access_token = None;
    let Some(reference) = identity.credential_ref.as_deref() else {
        return Err(WorkerFailure::MissingSecret);
    };
    let secret = match store.load(reference) {
        Ok(secret) => secret,
        Err(CredentialError::NotFound) => return Err(WorkerFailure::MissingSecret),
        Err(_) => return Err(WorkerFailure::Locked),
    };
    let response = match remote.refresh(&identity.origin, secret.as_str()) {
        Ok(response) => response,
        Err(_) => return Err(WorkerFailure::Unavailable),
    };
    match response.status {
        200 => {
            let credentials = client::http::parse_credentials(&response.body)
                .map_err(|_| WorkerFailure::InvalidResponse)?;
            if store
                .store(reference, credentials.refresh_secret.as_str())
                .is_err()
            {
                // The server already rotated the secret; never fall back to a
                // plaintext copy or the consumed value.
                return Err(WorkerFailure::Locked);
            }
            let token = credentials.access_token.to_string();
            cache.access_token = Some(Zeroizing::new(token.clone()));
            Ok(token)
        }
        401 | 403 => Err(WorkerFailure::ReauthRequired),
        _ => Err(remote_failure(&response)),
    }
}

/// Call one remote operation with the cached token. A 401 forces exactly one
/// refresh and retry; a second 401 marks only this profile reauthentication.
fn call_with_token<F>(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    mut call: F,
) -> Result<HttpResponse, WorkerFailure>
where
    F: FnMut(&str) -> Result<HttpResponse, ClientError>,
{
    let token = acquire_token(cache, identity, store, remote)?;
    let response = call(&token).map_err(|_| WorkerFailure::Unavailable)?;
    if response.status != 401 {
        return Ok(response);
    }
    // The cached token was rejected: force exactly one refresh before the
    // retry. Without clearing it, `acquire_token` would return the same token.
    cache.access_token = None;
    let token = acquire_token(cache, identity, store, remote)?;
    let response = call(&token).map_err(|_| WorkerFailure::Unavailable)?;
    if response.status == 401 {
        cache.access_token = None;
        return Err(WorkerFailure::ReauthRequired);
    }
    Ok(response)
}

fn remote_failure(response: &HttpResponse) -> WorkerFailure {
    let code = response
        .body
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match code {
        "" => WorkerFailure::InvalidResponse,
        "invalid_token" | "token_expired" | "device_revoked" | "grant_revoked"
        | "refresh_reuse" => WorkerFailure::ReauthRequired,
        other => WorkerFailure::Remote(other.to_owned()),
    }
}

fn create_channel(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    body: &Value,
) -> Result<RemoteCreated, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.create_channel(&identity.origin, token, body)
    })?;
    match response.status {
        200 | 201 => {
            let created = parse_created(&response.body)?;
            Ok(created)
        }
        409 => Err(WorkerFailure::Remote(remote_code(&response))),
        _ => Err(remote_failure(&response)),
    }
}

fn parse_created(body: &Value) -> Result<RemoteCreated, WorkerFailure> {
    Ok(RemoteCreated {
        channel_id: body_string(body, "channel_id")?,
        agent_id: body_string(body, "agent_id")?,
        agent_name: body_string(body, "agent")?,
        generation: body_i64(body, "generation").unwrap_or(1),
        visible_from_seq: body_i64(body, "visible_from_seq").unwrap_or(1),
        replayed: body
            .get("replayed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn join_preview(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    invite_id: &str,
    secret: &str,
) -> Result<RemotePreview, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.join_preview(&identity.origin, token, invite_id, secret)
    })?;
    if response.status != 200 {
        return Err(remote_failure(&response));
    }
    Ok(RemotePreview {
        origin: body_string(&response.body, "origin")?,
        org_id: body_string(&response.body, "org_id")?,
        org_name: body_string(&response.body, "org_name")?,
        channel_id: body_string(&response.body, "channel_id")?,
        channel_name: body_string(&response.body, "channel_name")?,
        display_name: optional_string(&response.body, "display_name"),
        inviter_account_id: optional_string(&response.body, "inviter_account_id"),
        offered_agent: optional_string(&response.body, "offered_agent"),
        history_policy: optional_string(&response.body, "history_policy"),
        visible_from_seq: body_i64(&response.body, "visible_from_seq").unwrap_or(1),
    })
}

fn join(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    invite_id: &str,
    secret: &str,
    expected_organisation: Option<&str>,
) -> Result<RemoteMembership, WorkerFailure> {
    // Preview first, without consuming the invitation, and refuse a different
    // organisation before the redeem request is sent.
    let preview = join_preview(cache, identity, store, remote, invite_id, secret)?;
    if Some(preview.org_id.as_str()) != expected_organisation {
        return Err(WorkerFailure::OrgMismatch);
    }
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.redeem(&identity.origin, token, invite_id, secret)
    })?;
    if response.status != 200 {
        return Err(remote_failure(&response));
    }
    Ok(RemoteMembership {
        channel_id: body_string(&response.body, "channel_id")?,
        name: body_string(&response.body, "name")?,
        agent_id: body_string(&response.body, "agent_id")?,
        agent_name: body_string(&response.body, "agent")?,
        generation: body_i64(&response.body, "generation").unwrap_or(1),
        visible_from_seq: body_i64(&response.body, "visible_from_seq").unwrap_or(1),
        history_policy: optional_string(&response.body, "history_policy"),
    })
}

fn reconcile(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    full: bool,
    replay: &[ReplayRequest],
    known_remote_ids: &[String],
) -> Result<ReconcileOutcome, WorkerFailure> {
    let mut replay_outcomes = Vec::new();
    for item in replay {
        let response = match call_with_token(cache, identity, store, remote, |token| {
            remote.create_channel(&identity.origin, token, &item.body)
        }) {
            Ok(response) => response,
            Err(failure) => {
                // Keep the provisioning row for a later retry with the same
                // operation ID; never delete it on a transport failure.
                replay_outcomes.push(ReplayOutcome::Failed {
                    channel_id: item.channel_id.clone(),
                    error: failure_code(&failure),
                });
                continue;
            }
        };
        match response.status {
            200 | 201 => match parse_created(&response.body) {
                Ok(remote_created) => replay_outcomes.push(ReplayOutcome::Created {
                    channel_id: item.channel_id.clone(),
                    remote: remote_created,
                }),
                Err(failure) => replay_outcomes.push(ReplayOutcome::Failed {
                    channel_id: item.channel_id.clone(),
                    error: failure_code(&failure),
                }),
            },
            409 => replay_outcomes.push(ReplayOutcome::Conflict {
                channel_id: item.channel_id.clone(),
            }),
            _ => replay_outcomes.push(ReplayOutcome::Failed {
                channel_id: item.channel_id.clone(),
                error: remote_code(&response),
            }),
        }
    }

    if !full {
        return Ok(ReconcileOutcome {
            replay: replay_outcomes,
            channels: Vec::new(),
        });
    }

    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.list_channels(&identity.origin, token)
    })?;
    if response.status != 200 {
        return Err(remote_failure(&response));
    }
    let channels = response
        .body
        .get("channels")
        .and_then(Value::as_array)
        .cloned()
        .ok_or(WorkerFailure::InvalidResponse)?;
    let mut summaries = Vec::with_capacity(channels.len());
    for channel in &channels {
        let remote_channel_id = body_string(channel, "channel_id")?;
        let name = body_string(channel, "name")?;
        let known = known_remote_ids.contains(&remote_channel_id);
        let agent = if known {
            None
        } else {
            remote_agent(
                cache,
                identity,
                store,
                remote,
                &remote_channel_id,
                identity.account_id.as_deref(),
            )?
        };
        summaries.push(RemoteChannelSummary {
            remote_channel_id,
            name,
            generation: body_i64(channel, "generation").unwrap_or(1),
            visible_from_seq: body_i64(channel, "visible_from_seq").unwrap_or(1),
            known,
            agent,
        });
    }
    Ok(ReconcileOutcome {
        replay: replay_outcomes,
        channels: summaries,
    })
}

/// Fetch one channel roster as a bounded JSON body.
fn fetch_roster(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
) -> Result<Value, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.channel_roster(&identity.origin, token, channel_id)
    })?;
    if response.status != 200 {
        return Err(remote_failure(&response));
    }
    Ok(response.body)
}

/// Run one authenticated JSON operation and return the server body.
fn remote_body<F>(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    mut call: F,
) -> Result<Value, WorkerFailure>
where
    F: FnMut(&str) -> Result<HttpResponse, ClientError>,
{
    let response = call_with_token(cache, identity, store, remote, &mut call)?;
    if !(200..300).contains(&response.status) {
        return Err(remote_failure(&response));
    }
    Ok(response.body)
}

/// Find this profile's agent in a remote channel roster. The account ID comes
/// from the verified profile row; caller-supplied identity is never used. A
/// transport or server error just means no membership could be attributed; an
/// authentication failure is propagated so only this profile pauses.
fn remote_agent(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    account_id: Option<&str>,
) -> Result<Option<(String, String)>, WorkerFailure> {
    let Some(account_id) = account_id else {
        return Ok(None);
    };
    let response = match call_with_token(cache, identity, store, remote, |token| {
        remote.channel_roster(&identity.origin, token, channel_id)
    }) {
        Ok(response) => response,
        Err(
            WorkerFailure::Unavailable | WorkerFailure::Remote(_) | WorkerFailure::InvalidResponse,
        ) => {
            return Ok(None);
        }
        Err(failure) => return Err(failure),
    };
    if response.status != 200 {
        return Ok(None);
    }
    let agents = response
        .body
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for agent in agents {
        if agent.get("account_id").and_then(Value::as_str) == Some(account_id) {
            let agent_id = body_string(&agent, "agent_id")?;
            let name = body_string(&agent, "name")?;
            return Ok(Some((agent_id, name)));
        }
    }
    Ok(None)
}

fn logout(
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    auth_http: &dyn AuthHttp,
) -> Result<(), WorkerFailure> {
    let Some(reference) = identity.credential_ref.as_deref() else {
        return Ok(());
    };
    match store.load(reference) {
        Ok(secret) => match auth_http.logout(&identity.origin, secret.as_str()) {
            Ok(()) | Err(ClientError::InvalidToken) => Ok(()),
            Err(ClientError::ServiceUnavailable) => Err(WorkerFailure::Unavailable),
            Err(_) => Err(WorkerFailure::InvalidResponse),
        },
        Err(CredentialError::NotFound) => Ok(()),
        Err(_) => Err(WorkerFailure::Locked),
    }
}

fn failure_code(failure: &WorkerFailure) -> String {
    match failure {
        WorkerFailure::Unavailable => "remote_unavailable".to_owned(),
        WorkerFailure::ReauthRequired => "invalid_token".to_owned(),
        WorkerFailure::Locked => "credential_store_unavailable".to_owned(),
        WorkerFailure::MissingSecret => "credential_not_found".to_owned(),
        WorkerFailure::Remote(code) => code.clone(),
        WorkerFailure::InvalidResponse => "invalid_response".to_owned(),
        WorkerFailure::OrgMismatch => "profile_org_mismatch".to_owned(),
    }
}

fn remote_code(response: &HttpResponse) -> String {
    response
        .body
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("remote_error")
        .to_owned()
}

fn body_string(body: &Value, key: &str) -> Result<String, WorkerFailure> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(WorkerFailure::InvalidResponse)
}

fn optional_string(body: &Value, key: &str) -> Option<String> {
    body.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn body_i64(body: &Value, key: &str) -> Option<i64> {
    body.get(key).and_then(Value::as_i64)
}

/// A worker panic or auth failure must not stop the accept loop. The daemon
/// reports readiness before any reconciliation job is submitted.
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct NeverRemote;

    impl RemoteApi for NeverRemote {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
    }

    struct NoAuth;

    impl AuthHttp for NoAuth {
        fn logout(&self, _: &str, _: &str) -> Result<(), ClientError> {
            panic!("logout must not be called")
        }
    }

    fn identity() -> WorkerIdentity {
        WorkerIdentity {
            profile_id: "profile".to_owned(),
            name: "engineering".to_owned(),
            origin: "https://comms.example.test".to_owned(),
            organisation_id: Some("org".to_owned()),
            account_id: Some("account".to_owned()),
            credential_ref: Some("postquay/profile".to_owned()),
        }
    }

    #[test]
    fn a_missing_worker_never_pretends_to_submit() {
        let mut workers = WorkerRegistry::new(
            Arc::new(crate::client::credential::MemoryStore::new()),
            Arc::new(NoAuth),
            Arc::new(NeverRemote),
        );
        assert!(workers.submit("profile", WorkerRequest::Logout).is_none());
        assert!(!workers.is_running("profile"));
        assert!(!workers.ensure(identity(), None) || workers.is_running("profile"));
        workers.stop_all();
        assert!(!workers.is_running("profile"));
    }

    fn refresh_response() -> HttpResponse {
        HttpResponse {
            status: 200,
            body: serde_json::json!({
                "account": {
                    "account_id": "account",
                    "username": "synthetic",
                    "subject": "subject",
                    "issuer": "https://id.example.test",
                },
                "device": {"device_id": "device", "hostname_label": "host"},
                "access_token": "pqa_ROTATED",
                "access_expires_at": "2026-01-01T00:15:00Z",
                "refresh_secret": "pqr_ROTATED",
                "refresh_expires_at": "2026-02-01T00:00:00Z",
            }),
        }
    }

    #[derive(Default)]
    struct RefreshOnce {
        refreshes: AtomicUsize,
        creates: AtomicUsize,
    }

    impl RefreshOnce {
        fn refreshes(&self) -> usize {
            self.refreshes.load(Ordering::SeqCst)
        }
        fn creates(&self) -> usize {
            self.creates.load(Ordering::SeqCst)
        }
    }

    impl RemoteApi for RefreshOnce {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            self.refreshes.fetch_add(1, Ordering::SeqCst);
            Ok(refresh_response())
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            let call = self.creates.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                Ok(HttpResponse {
                    status: 401,
                    body: serde_json::json!({"error": {"code": "token_expired"}}),
                })
            } else {
                Ok(HttpResponse {
                    status: 201,
                    body: serde_json::json!({
                        "channel_id": "00000000-0000-4000-8000-0000000000c1",
                        "agent_id": "00000000-0000-4000-8000-0000000000a1",
                        "agent": "alpha",
                        "generation": 1,
                        "visible_from_seq": 1,
                    }),
                })
            }
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
    }

    struct AlwaysUnauthorized;

    impl RemoteApi for AlwaysUnauthorized {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            Ok(refresh_response())
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            Ok(HttpResponse {
                status: 401,
                body: serde_json::json!({"error": {"code": "invalid_token"}}),
            })
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
    }

    #[test]
    fn a_401_forces_exactly_one_refresh_and_retry() {
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let remote = RefreshOnce::default();
        let mut cache = TokenCache {
            access_token: Some(Zeroizing::new("pqa_OLD".to_owned())),
        };
        let identity = identity();
        let response = call_with_token(&mut cache, &identity, &store, &remote, |token| {
            remote.create_channel("https://comms.example.test", token, &Value::Null)
        })
        .expect("retry succeeds");
        assert_eq!(response.status, 201);
        assert_eq!(remote.creates(), 2);
        assert_eq!(remote.refreshes(), 1);
        assert_eq!(
            cache.access_token.as_deref().map(String::as_str),
            Some("pqa_ROTATED")
        );
    }

    #[test]
    fn a_second_401_clears_the_token_and_requires_reauthentication() {
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let remote = AlwaysUnauthorized;
        let mut cache = TokenCache {
            access_token: Some(Zeroizing::new("pqa_OLD".to_owned())),
        };
        let identity = identity();
        let failure = match call_with_token(&mut cache, &identity, &store, &remote, |token| {
            remote.create_channel("https://comms.example.test", token, &Value::Null)
        }) {
            Ok(_) => panic!("the second 401 must fail"),
            Err(failure) => failure,
        };
        assert_eq!(failure, WorkerFailure::ReauthRequired);
        assert!(cache.access_token.is_none());
    }

    #[test]
    fn identity_copies_only_non_secret_metadata() {
        let identity = identity();
        assert_eq!(identity.credential_ref.as_deref(), Some("postquay/profile"));
        assert!(
            !identity
                .credential_ref
                .as_deref()
                .unwrap()
                .starts_with("pqr_")
        );
        assert_eq!(status_for(&WorkerFailure::Locked), WorkerStatus::Locked);
        assert_eq!(
            status_for(&WorkerFailure::ReauthRequired),
            WorkerStatus::ReauthRequired {
                error: "invalid_token".to_owned()
            }
        );
        assert_eq!(
            failure_code(&WorkerFailure::Unavailable),
            "remote_unavailable"
        );
    }
}
