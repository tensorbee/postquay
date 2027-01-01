//! JSON routes for the web application.

use crate::server::action_approvals::{self, Decision};
use crate::server::{coordinator_conversation, fleet_audit, fleet_cockpit};

use super::passkeys::{self, Site};
use super::passwords::{self, Saved};
use super::sessions::{self, ChallengePurpose, NewSession, Registrant, WebSession};
use super::{address, set_cookies};
use crate::server::context::{AuthContext, MembershipState, OrgKind, OrgRole};
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::http::{invite_view, writer_error_response};
use crate::server::people::{self, InvitePurpose, SetupInput};
use crate::server::{
    AppState, AuthRuntime, Readiness, approvals, limiter, routes, stream, sync, tenancy,
};
use axum::extract::{Extension, Path, Query, State};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::broadcast::error::RecvError;
use zeroize::Zeroizing;

const DAY_SECONDS: u64 = 86_400;
const MAX_ACTIVITY: i64 = 100;

/// Routes that need no session.
pub fn open_routes() -> Router<AppState> {
    Router::new()
        .route("/web/api/state", get(state))
        .route("/web/api/setup", post(setup))
        .route("/web/api/invite", post(invite_view))
        .route("/web/api/link", post(open_link))
        .route("/web/api/join/start", post(join_start))
        .route("/web/api/join", post(join_finish))
        .route("/web/api/join/password", post(join_password))
        .route("/web/api/sign-in/start", post(sign_in_start))
        .route("/web/api/sign-in", post(sign_in))
        .route("/web/api/sign-in/password", post(sign_in_password))
}

pub fn session_routes() -> Router<AppState> {
    Router::new()
        .route("/web/api/sign-out", post(sign_out))
        .route("/web/api/organisation", patch(rename))
        .route("/web/api/activity", get(activity))
        .route("/web/api/people", get(list_people).post(add_person))
        .route(
            "/web/api/people/{account_id}",
            patch(change_person).delete(remove_person),
        )
        .route("/web/api/people/{account_id}/link", post(person_link))
        .route("/web/api/computers", get(list_computers).post(add_computer))
        .route("/web/api/computers/{device_id}", delete(remove_computer))
        .route("/web/api/keys", get(list_keys).post(add_key))
        .route("/web/api/keys/{key_id}", delete(remove_key))
        .route("/web/api/password", post(change_password))
        .route("/web/api/password/confirm", post(confirm_password))
        .route("/web/api/passkeys", get(list_passkeys).post(add_passkey))
        .route("/web/api/passkeys/start", post(start_passkey))
        .route("/web/api/passkeys/{passkey_id}", delete(remove_passkey))
        .route("/web/api/channels", get(routes::channels::list_channels))
        .route("/web/api/channels/{channel_id}", get(channel))
        .route("/web/api/channels/{channel_id}/messages", get(messages))
        .route("/web/api/channels/{channel_id}/tasks", get(channel_tasks))
        .route(
            "/web/api/channels/{channel_id}/lifecycle",
            get(routes::lifecycle::status),
        )
        .route(
            "/web/api/channels/{channel_id}/lifecycle/preview",
            post(routes::lifecycle::preview),
        )
        .route(
            "/web/api/channels/{channel_id}/lifecycle/archive",
            post(routes::lifecycle::archive),
        )
        .route(
            "/web/api/channels/{channel_id}/lifecycle/restore",
            post(routes::lifecycle::restore),
        )
        .route(
            "/web/api/channels/{channel_id}/lifecycle/purge",
            post(routes::lifecycle::purge),
        )
        .route(
            "/web/api/channels/{channel_id}/lifecycle/purge-approve",
            post(routes::lifecycle::purge_approve),
        )
        .route(
            "/web/api/channels/{channel_id}/retention",
            get(routes::retention::status),
        )
        .route(
            "/web/api/channels/{channel_id}/retention/preview",
            post(routes::retention::preview),
        )
        .route(
            "/web/api/channels/{channel_id}/retention/trim",
            post(routes::retention::trim),
        )
        .route(
            "/web/api/channels/{channel_id}/reviews",
            get(channel_reviews),
        )
        .route(
            "/web/api/channels/{channel_id}/reviews/{review_id}",
            get(channel_review),
        )
        .route(
            "/web/api/channels/{channel_id}/messages/{message_id}/attachments/{attachment_index}",
            get(routes::uploads::download_attachment),
        )
        .route(
            "/web/api/action-approvals/{approval_id}",
            get(action_approval).post(decide_action),
        )
        .route(
            "/web/api/action-approvals/{approval_id}/start",
            post(start_action_approval),
        )
        .route("/web/api/fleet", get(fleet_projects))
        .route("/web/api/fleet/{project}", get(fleet_project))
        .route("/web/api/fleet/{project}/search", get(fleet_search))
        .route("/web/api/fleet/{project}/promote", post(fleet_promote))
        .route(
            "/web/api/fleet/{project}/instruction-preview",
            post(instruction_preview),
        )
        .route(
            "/web/api/fleet/{project}/instruction-confirm",
            post(instruction_confirm),
        )
        .route("/web/api/fleet/{project}/send", post(fleet_send))
        .route(
            "/web/api/fleet/{project}/conversation",
            get(conversation_read).post(conversation_send),
        )
        .route("/web/api/approvals", get(list_approvals))
        .route(
            "/web/api/approvals/{approval_id}",
            get(approval).post(approve),
        )
        .route(
            "/web/api/approvals/{approval_id}/start",
            post(start_approval),
        )
}

pub fn live_routes() -> Router<AppState> {
    Router::new().route("/web/api/live", get(live))
}

type Reply = Result<Response, AuthError>;

fn runtime(state: &AppState) -> Result<Arc<AuthRuntime>, AuthError> {
    state.auth().ok_or(AuthError::Internal)
}

/// Run one write on the writer thread and shape its result.
async fn write<T: Send + 'static>(
    state: &AppState,
    work: impl FnOnce(&mut Connection, SystemTime) -> Result<T, AuthError> + Send + 'static,
    reply: impl FnOnce(T) -> Response,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    match runtime.writer.run(work).await {
        Ok(Ok(value)) => reply(value),
        Ok(Err(error)) => error.into_response(),
        Err(error) => writer_error_response(error),
    }
}

fn in_transaction<T>(
    connection: &mut Connection,
    work: impl FnOnce(&Transaction<'_>) -> Result<T, AuthError>,
) -> Result<T, AuthError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let value = work(&transaction)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(value)
}

fn json_reply(value: Value) -> Response {
    Json(value).into_response()
}

fn done() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

/// Admin routes re-read the role inside their own transaction.
fn require_admin(transaction: &Transaction<'_>, context: &AuthContext) -> Result<(), AuthError> {
    if people::org_context(transaction, &context.org.org_id, &context.account_id)?
        .role
        .is_admin()
    {
        Ok(())
    } else {
        Err(AuthError::Forbidden)
    }
}

async fn site(state: &AppState) -> Result<Site, AuthError> {
    let runtime = runtime(state)?;
    Site::new(&address(state, &runtime).await).ok_or(AuthError::PasskeyRejected)
}

/// Count a wrong code, passkey or password against its source and refuse a noisy one.
struct Guard {
    source: std::net::IpAddr,
    /// What a new session replaces. The browser forgets it, so it ends.
    replaces: Option<[u8; 32]>,
}

impl Guard {
    fn check(
        state: &AppState,
        extensions: &Extensions,
        headers: &HeaderMap,
    ) -> Result<Self, AuthError> {
        let source = limiter::source(extensions, headers);
        if state.limiter().is_blocked(&source) {
            return Err(AuthError::TooManyAttempts);
        }
        Ok(Self {
            source,
            replaces: super::current_session(headers),
        })
    }

    fn note(&self, state: &AppState, error: &AuthError) {
        if matches!(
            error,
            AuthError::InviteNotFound
                | AuthError::PasskeyRejected
                | AuthError::WrongPassword
                | AuthError::InvalidToken
        ) {
            state.limiter().failed(self.source);
        }
    }
}

/// Start a browser session from an unauthenticated write inside one
/// `BEGIN IMMEDIATE` transaction so session creation and replacing any prior
/// cookie share a single fsync and commit atomically (ARCH49-003).
async fn begin_session<S: Into<Option<NewSession>> + Send + 'static>(
    state: &AppState,
    guard: Guard,
    work: impl FnOnce(&rusqlite::Transaction<'_>, SystemTime) -> Result<S, AuthError> + Send + 'static,
) -> Reply {
    let runtime = runtime(state)?;
    let secure = address(state, &runtime).await.starts_with("https://");
    let replaces = guard.replaces;
    let begun = runtime
        .writer
        .run(move |connection, now| {
            let transaction = sessions::begin(connection)?;
            let session: Option<NewSession> = work(&transaction, now)?.into();
            if let (Some(session), Some(replaced)) = (&session, replaces) {
                sessions::replace_in(&transaction, &replaced, session, now)?;
            }
            transaction.commit().map_err(|_| AuthError::Internal)?;
            Ok(session)
        })
        .await;
    Ok(match begun {
        Ok(Ok(session)) => {
            let Some(session) = session else {
                // Whoever was signed in stays so. The page can tell this apart.
                return Ok(json_reply(json!({ "signed_in": false })));
            };
            let mut response = done();
            set_cookies(
                &mut response,
                &session.session,
                &session.csrf,
                session.seconds,
                secure,
            );
            response
        }
        Ok(Err(error)) => {
            guard.note(state, &error);
            error.into_response()
        }
        Err(error) => writer_error_response(error),
    })
}

/// What the page shows first. It names nothing about the organisation until
/// someone has signed in.
async fn state(State(state): State<AppState>, headers: HeaderMap) -> Reply {
    let runtime = runtime(&state)?;
    let needs_setup = runtime.read(people::needs_setup).await?;
    let address = address(&state, &runtime).await;
    let me = match super::read_session(&state, &headers).await {
        Ok(session) => {
            let context = session.context.clone();
            let (name, handle, has_password, has_passkey) = runtime
                .read(move |connection| {
                    let org_id = &context.org.org_id;
                    let account_id = &context.account_id;
                    Ok((
                        people::display_name(connection, account_id)?,
                        people::handle(connection, account_id)?,
                        passwords::of(connection, org_id, account_id)?.is_some(),
                        !sessions::list_passkeys(connection, &context)?.is_empty(),
                    ))
                })
                .await?;
            json!({
                "account_id": session.context.account_id,
                "name": name,
                "handle": handle,
                "has_password": has_password,
                "has_passkey": has_passkey,
                "organisation_id": session.context.org.org_id,
                "organisation": session.context.org.name,
                "admin": session.context.org.role.is_admin(),
                "can_change": session.strong,
            })
        }
        Err(AuthError::SignInRequired) => Value::Null,
        Err(error) => return Err(error),
    };
    Ok(json_reply(json!({
        "needs_setup": needs_setup,
        "address": address,
        "address_is_set": runtime.public_origin().await.is_some(),
        "passkeys_work": Site::new(&address).is_some(),
        "version": env!("CARGO_PKG_VERSION"),
        "me": me,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Setup {
    code: String,
    organisation: String,
    name: String,
    address: String,
}

async fn setup(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<Setup>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let Json(body) = body.ok_or(AuthError::InvalidPayload)?;
    let runtime = runtime(&state)?;
    if !state.check_setup_code(&body.code) {
        let needs_setup = runtime.read(people::needs_setup).await?;
        if !needs_setup {
            return Err(AuthError::AlreadySetUp);
        }
        guard.note(&state, &AuthError::InviteNotFound);
        return Err(AuthError::InviteNotFound);
    }
    let origin = match &runtime.public_origin {
        Some(origin) => origin.clone(),
        None => {
            crate::client::validate_origin(&body.address).map_err(|_| AuthError::InvalidPayload)?
        }
    };
    let input = SetupInput {
        organisation: body.organisation,
        person: body.name,
        public_origin: Some(origin.clone()),
    };
    Ok(write(
        &state,
        move |connection, now| people::setup(connection, &input, now),
        |outcome| {
            state.clear_setup_code();
            json_reply(json!({ "link": format!("{origin}/join/{}", outcome.code.as_str()) }))
        },
    )
    .await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Code {
    code: String,
}

async fn open_link(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<Code>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let code = Zeroizing::new(body.ok_or(AuthError::InvalidPayload)?.0.code);
    let current = super::read_session(&state, &headers).await.ok();
    begin_session(&state, guard, move |transaction, now| {
        sessions::redeem_link_in(transaction, &code, current.as_ref(), now)
    })
    .await
}

fn creation_options(site: &Site, start: &sessions::RegistrationStart) -> Value {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    json!({
        "challenge": start.challenge,
        "site": site.id,
        "user_id": URL_SAFE_NO_PAD.encode(start.user_id),
        "handle": start.handle,
        "name": start.name,
        "algorithms": [passkeys::ES256, passkeys::RS256],
        "existing": start.existing.iter()
            .map(|id| URL_SAFE_NO_PAD.encode(id))
            .collect::<Vec<_>>(),
    })
}

/// The invite behind this code, if it can still be used in a browser. A reader
/// answers, so a link that is over never holds up the writes of others.
async fn open_invite(
    state: &AppState,
    guard: &Guard,
    code: &Zeroizing<String>,
) -> Result<people::InviteView, AuthError> {
    let now = state.clock().now();
    let wanted = code.clone();
    let invite = runtime(state)?
        .read(move |connection| people::view_invite(connection, &wanted, now))
        .await
        .inspect_err(|error| guard.note(state, error))?;
    if !invite.adds_passkey {
        return Err(AuthError::InviteConsumed);
    }
    Ok(invite)
}

async fn join_start(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<Code>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let code = Zeroizing::new(body.ok_or(AuthError::InvalidPayload)?.0.code);
    open_invite(&state, &guard, &code).await?;
    // Every start is a write, so one sender gets only so many of them.
    if state.sign_in_starts().is_blocked(&guard.source) {
        return Err(AuthError::TooManyAttempts);
    }
    state.sign_in_starts().failed(guard.source);
    let site = site(&state).await?;
    let runtime = runtime(&state)?;
    let started = runtime
        .writer
        .run(move |connection, now| {
            sessions::start_registration(connection, &Registrant::Invite(code), now)
        })
        .await;
    Ok(match started {
        Ok(Ok(start)) => json_reply(creation_options(&site, &start)),
        Ok(Err(error)) => {
            guard.note(&state, &error);
            error.into_response()
        }
        Err(error) => writer_error_response(error),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPasskeyBody {
    #[serde(default)]
    code: Option<String>,
    label: String,
    passkey: Value,
}

async fn join_finish(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<NewPasskeyBody>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let Json(body) = body.ok_or(AuthError::InvalidPayload)?;
    let code = Zeroizing::new(body.code.ok_or(AuthError::InvalidPayload)?);
    open_invite(&state, &guard, &code).await?;
    let passkey = passkeys::register(&body.passkey, &site(&state).await?)?;
    begin_session(&state, guard, move |transaction, now| {
        sessions::finish_registration_in(
            transaction,
            &Registrant::Invite(code),
            &passkey,
            &body.label,
            now,
        )
    })
    .await
}

async fn sign_in_start(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    // Every start is a write, so one sender gets only so many of them.
    if state.sign_in_starts().is_blocked(&guard.source) {
        return Err(AuthError::TooManyAttempts);
    }
    state.sign_in_starts().failed(guard.source);
    let site = site(&state).await?;
    Ok(write(
        &state,
        |connection, now| {
            sessions::new_challenge(connection, ChallengePurpose::SignIn, None, None, now)
        },
        |challenge| json_reply(json!({ "challenge": challenge, "site": site.id })),
    )
    .await)
}

async fn sign_in(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let Json(body) = body.ok_or(AuthError::InvalidPayload)?;
    let site = site(&state).await?;
    let assertion = passkeys::read_assertion(&body, &site)?;
    begin_session(&state, guard, move |transaction, now| {
        sessions::sign_in_in(transaction, &assertion, &site, now)
    })
    .await
}

/// Check a typed password before a write uses it. Wrong ones count against the
/// sender and against the person.
async fn check_password(
    state: &AppState,
    guard: &Guard,
    typed: &str,
    saved: Vec<Saved>,
    password: Zeroizing<String>,
) -> Result<Vec<Saved>, AuthError> {
    // Counted before the slow work, so a sender that hangs up is counted too.
    let counted = std::sync::atomic::AtomicBool::new(false);
    let blocked = || {
        let blocked = state.limiter().is_blocked(&guard.source);
        if !blocked {
            state.limiter().failed(guard.source);
            counted.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        blocked
    };
    let checked = state
        .passwords()
        .check(typed, saved, password, state.clock().now(), blocked)
        .await;
    let guessed = matches!(
        checked,
        Err(AuthError::WrongPassword | AuthError::TooManyAttempts)
    );
    if !guessed && counted.into_inner() {
        state.limiter().refund(&guard.source);
    }
    checked
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JoinPassword {
    code: Zeroizing<String>,
    password: Zeroizing<String>,
}

/// Choose a password on a link's page.
async fn join_password(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<JoinPassword>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let Json(JoinPassword { code, password }) = body.ok_or(AuthError::InvalidPayload)?;
    let invite = open_invite(&state, &guard, &code).await?;
    passwords::check_new(&password, &[&invite.handle, &invite.name, &invite.org_name])?;
    let hash = state.passwords().hash(password).await?;
    let reply = begin_session(&state, guard, move |transaction, now| {
        sessions::join_with_password_in(transaction, code, &hash, now)
    })
    .await?;
    if reply.status().is_success() {
        // Guesses at the old password no longer keep its owner out.
        state.passwords().forget(&invite.org_id, &invite.account_id);
    }
    Ok(reply)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NamePassword {
    name: String,
    password: Zeroizing<String>,
    /// The answer when the same password opens several organisations.
    #[serde(default)]
    organisation_id: Option<String>,
}

async fn sign_in_password(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<NamePassword>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let Json(body) = body.ok_or(AuthError::InvalidPayload)?;
    let (name, wanted) = (body.name.clone(), body.organisation_id);
    let saved = runtime(&state)?
        .read(move |connection| passwords::find(connection, &name, wanted.as_deref()))
        .await?;
    let mut opened = check_password(&state, &guard, &body.name, saved, body.password).await?;
    // Two people of one organisation with the same name and the same password:
    // the one whose short name was typed comes first.
    let mut seen = HashSet::new();
    opened.retain(|entry| seen.insert(entry.org_id.clone()));
    if opened.len() > 1 {
        return Ok(json_reply(json!({
            "organisations": opened.iter()
                .map(|entry| json!({ "organisation_id": entry.org_id, "name": entry.org_name }))
                .collect::<Vec<_>>(),
        })));
    }
    let checked = opened.pop().ok_or(AuthError::WrongPassword)?;
    begin_session(&state, guard, move |transaction, now| {
        sessions::sign_in_with_password_in(transaction, &checked, now)
    })
    .await
}

/// Check the password of the person who is already signed in.
async fn check_own_password(
    state: &AppState,
    guard: &Guard,
    context: &AuthContext,
    password: Zeroizing<String>,
) -> Result<Saved, AuthError> {
    let (org_id, account_id) = (context.org.org_id.clone(), context.account_id.clone());
    let saved = runtime(state)?
        .read(move |connection| passwords::of(connection, &org_id, &account_id))
        .await?
        .ok_or(AuthError::WrongPassword)?;
    check_password(state, guard, "", vec![saved], password)
        .await?
        .pop()
        .ok_or(AuthError::WrongPassword)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangePassword {
    #[serde(default)]
    current: Option<Zeroizing<String>>,
    password: Zeroizing<String>,
}

async fn change_password(
    State(state): State<AppState>,
    Extension(session): Extension<WebSession>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<ChangePassword>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let Json(body) = body.ok_or(AuthError::InvalidPayload)?;
    let account_id = session.context.account_id.clone();
    let (handle, name) = runtime(&state)?
        .read(move |connection| {
            Ok((
                people::handle(connection, &account_id)?,
                people::display_name(connection, &account_id)?,
            ))
        })
        .await?;
    passwords::check_new(&body.password, &[&handle, &name, &session.context.org.name])?;
    let checked = match body.current {
        Some(current) => Some(check_own_password(&state, &guard, &session.context, current).await?),
        None => None,
    };
    let hash = state.passwords().hash(body.password).await?;
    Ok(write(
        &state,
        move |connection, now| {
            sessions::change_password(connection, &session, checked.as_ref(), &hash, now)
        },
        |()| done(),
    )
    .await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Password {
    password: Zeroizing<String>,
}

/// Prove that the person is still here. The browser gets a new session, which
/// is recent enough to add a passkey.
async fn confirm_password(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<Password>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let password = body.ok_or(AuthError::InvalidPayload)?.0.password;
    let checked = check_own_password(&state, &guard, &context, password).await?;
    begin_session(&state, guard, move |transaction, now| {
        sessions::sign_in_with_password_in(transaction, &checked, now)
    })
    .await
}

async fn sign_out(
    State(state): State<AppState>,
    Extension(session): Extension<WebSession>,
) -> Reply {
    let runtime = runtime(&state)?;
    let secure = address(&state, &runtime).await.starts_with("https://");
    Ok(write(
        &state,
        move |connection, now| sessions::sign_out(connection, &session.session_hash, now),
        |()| {
            let mut response = done();
            set_cookies(&mut response, "", "", 0, secure);
            response
        },
    )
    .await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Name {
    name: String,
}

async fn rename(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Extension(session): Extension<WebSession>,
    body: Option<Json<Name>>,
) -> Reply {
    let name = people::clean_name(
        &body.ok_or(AuthError::InvalidPayload)?.0.name,
        tenancy::MAX_ORG_NAME,
    )?;
    Ok(write(
        &state,
        move |connection, now| {
            in_transaction(connection, |transaction| {
                sessions::goes_on(transaction, &session.session_hash, now)?;
                require_admin(transaction, &context)?;
                transaction
                    .execute(
                        "UPDATE organisations SET name = ?1 WHERE org_id = ?2",
                        params![name, context.org.org_id],
                    )
                    .map_err(|_| AuthError::Internal)?;
                tenancy::write_audit(
                    transaction,
                    &context.org.org_id,
                    Some(&context.account_id),
                    "organisation_rename",
                    None,
                    None,
                    &rfc3339_utc(now),
                )
            })
        },
        |()| done(),
    )
    .await)
}

/// Run a query and turn every row into JSON.
fn rows(
    connection: &Connection,
    sql: &str,
    parameters: &[&dyn rusqlite::ToSql],
    shape: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
) -> Result<Vec<Value>, AuthError> {
    let mut statement = connection.prepare(sql).map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(parameters, |row| shape(row))
        .map_err(|_| AuthError::Internal)?;
    rows.collect::<Result<_, _>>()
        .map_err(|_| AuthError::Internal)
}

async fn activity(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Reply {
    // Everyone sees what was done to their own account, such as a new link or
    // key; administrators see everything.
    let entries = runtime(&state)?
        .read(move |connection| {
            rows(
                connection,
                "SELECT l.action, COALESCE(a.username, a.subject), COALESCE(t.username, t.subject),
                        d.hostname_label, l.created_at
                 FROM org_audit l
                 LEFT JOIN accounts a ON a.account_id = l.actor_account_id
                 LEFT JOIN accounts t ON t.account_id = l.target_account_id
                 LEFT JOIN devices d ON d.device_id = l.target_device_id
                 WHERE l.org_id = ?1
                   AND (?3 OR l.target_account_id = ?4 OR l.actor_account_id = ?4)
                 ORDER BY l.created_at DESC, l.rowid DESC LIMIT ?2",
                &[
                    &context.org.org_id,
                    &MAX_ACTIVITY,
                    &context.org.role.is_admin(),
                    &context.account_id,
                ],
                |row| {
                    Ok(json!({
                        "action": row.get::<_, String>(0)?,
                        "actor": row.get::<_, Option<String>>(1)?,
                        "person": row.get::<_, Option<String>>(2)?,
                        "computer": row.get::<_, Option<String>>(3)?,
                        "at": row.get::<_, String>(4)?,
                    }))
                },
            )
        })
        .await?;
    Ok(json_reply(json!({ "activity": entries })))
}

const LIST_PEOPLE_SQL: &str =
    "SELECT a.account_id, a.subject, COALESCE(a.username, a.subject), m.role, m.state,
            EXISTS(SELECT 1 FROM devices d CROSS JOIN device_org_grants g
                       ON g.device_id = d.device_id
                   WHERE d.account_id = m.account_id
                     AND g.org_id = m.org_id AND g.account_id = m.account_id
                     AND g.state = 'active' AND COALESCE(d.platform, '') <> 'web'),
            EXISTS(SELECT 1 FROM passkeys p
                   WHERE p.account_id = m.account_id AND p.org_id = m.org_id)
            OR EXISTS(SELECT 1 FROM passwords w
                   WHERE w.account_id = m.account_id AND w.org_id = m.org_id),
            m.kind
     FROM org_memberships m JOIN accounts a ON a.account_id = m.account_id
     WHERE m.org_id = ?1 AND m.state <> 'removed'
     ORDER BY COALESCE(a.username, a.subject) COLLATE NOCASE";

async fn list_people(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Reply {
    let people = runtime(&state)?
        .read(move |connection| {
            rows(connection, LIST_PEOPLE_SQL, &[&context.org.org_id], |row| {
                Ok(json!({
                    "account_id": row.get::<_, String>(0)?,
                    "handle": row.get::<_, String>(1)?,
                    "name": row.get::<_, String>(2)?,
                    "role": row.get::<_, String>(3)?,
                    "state": row.get::<_, String>(4)?,
                    "has_computer": row.get::<_, bool>(5)?,
                    "can_sign_in": row.get::<_, bool>(6)?,
                    "workload": row.get::<_, String>(7)? == "workload",
                }))
            })
        })
        .await?;
    Ok(json_reply(json!({ "people": people })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPerson {
    name: String,
    #[serde(default)]
    admin: bool,
    /// `restore` or `new`, after `member_removed` asked which.
    #[serde(default)]
    returning: Option<String>,
}

/// The link to show once, with the address people use.
async fn link_reply(
    state: &AppState,
    work: impl FnOnce(&mut Connection, SystemTime) -> Result<Zeroizing<String>, AuthError>
    + Send
    + 'static,
) -> Reply {
    let origin = address(state, &*runtime(state)?).await;
    Ok(write(state, work, |code| {
        json_reply(json!({ "link": format!("{origin}/join/{}", code.as_str()) }))
    })
    .await)
}

async fn add_person(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Extension(session): Extension<WebSession>,
    body: Option<Json<NewPerson>>,
) -> Reply {
    let Json(body) = body.ok_or(AuthError::InvalidPayload)?;
    let returning = people::Returning::parse(body.returning.as_deref())?;
    link_reply(&state, move |connection, now| {
        in_transaction(connection, |transaction| {
            sessions::still_recent(transaction, &session, now)?;
            require_admin(transaction, &context)?;
            let account_id = people::add_person(
                transaction,
                &context.org.org_id,
                &people::NewPerson {
                    name: &body.name,
                    role: if body.admin {
                        OrgRole::Admin
                    } else {
                        OrgRole::Member
                    },
                    kind: OrgKind::Human,
                    returning,
                },
                Some(&context.account_id),
                "member_add",
                &rfc3339_utc(now),
            )?;
            people::create_invite(
                transaction,
                &context.org.org_id,
                &account_id,
                InvitePurpose::Person,
                Some(&context.account_id),
                now,
            )
        })
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkPurpose {
    purpose: String,
}

/// A new join link, for someone who never joined or lost every way in, or a
/// sign-in reset. Someone who can already get in connects computers themselves:
/// a join link made for them would let its maker act as them unnoticed. A reset
/// is noticed, because it ends the old ways in and their browsers, so it needs
/// one to end. The server operator can still make either link for anybody.
async fn person_link(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Extension(session): Extension<WebSession>,
    Path(account_id): Path<String>,
    body: Option<Json<LinkPurpose>>,
) -> Reply {
    let purpose = InvitePurpose::parse(&body.ok_or(AuthError::InvalidPayload)?.0.purpose)
        .filter(|purpose| *purpose != InvitePurpose::Computer)
        .ok_or(AuthError::InvalidPayload)?;
    link_reply(&state, move |connection, now| {
        in_transaction(connection, |transaction| {
            sessions::still_recent(transaction, &session, now)?;
            require_admin(transaction, &context)?;
            let org_id = &context.org.org_id;
            if !people::may_make_link(transaction, org_id, &account_id, purpose)? {
                return Err(AuthError::Forbidden);
            }
            people::create_invite(
                transaction,
                org_id,
                &account_id,
                purpose,
                Some(&context.account_id),
                now,
            )
        })
    })
    .await
}

/// Taking access away needs nothing more. Giving a person more of it is as
/// lasting as a link or a key.
async fn change_person(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Extension(session): Extension<WebSession>,
    Path(account_id): Path<String>,
    body: Option<Json<Value>>,
) -> Reply {
    let Json(body) = body.ok_or(AuthError::InvalidPayload)?;
    if uuid::Uuid::parse_str(&account_id).is_err() {
        return Err(AuthError::InvalidPayload);
    }
    let (role, change) = routes::admin::parse_patch_member(&body)?;
    let gives = role == Some(OrgRole::Admin) || change == Some(MembershipState::Active);
    Ok(write(
        &state,
        move |connection, now| {
            let allowed = |transaction: &Transaction<'_>| {
                if gives {
                    sessions::still_recent(transaction, &session, now)
                } else {
                    sessions::goes_on(transaction, &session.session_hash, now)
                }
            };
            tenancy::patch_member_if(
                connection,
                &context,
                &account_id,
                role,
                change,
                now,
                allowed,
            )
        },
        |member| json_reply(routes::admin::member_json(&member)),
    )
    .await)
}

async fn remove_person(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Extension(session): Extension<WebSession>,
    Path(account_id): Path<String>,
) -> Reply {
    if uuid::Uuid::parse_str(&account_id).is_err() {
        return Err(AuthError::InvalidPayload);
    }
    Ok(write(
        &state,
        move |connection, now| {
            tenancy::delete_member_if(connection, &context, &account_id, now, |transaction| {
                sessions::goes_on(transaction, &session.session_hash, now)
            })
        },
        |()| StatusCode::NO_CONTENT.into_response(),
    )
    .await)
}

async fn list_computers(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Reply {
    let computers = runtime(&state)?
        .read(move |connection| {
            rows(
                connection,
                "SELECT d.device_id, d.hostname_label, d.platform, d.last_seen_at, d.account_id,
                        COALESCE(a.username, a.subject)
                 FROM device_org_grants g
                 JOIN devices d ON d.device_id = g.device_id
                 JOIN accounts a ON a.account_id = d.account_id
                 WHERE g.org_id = ?1 AND g.state = 'active' AND d.revoked_at IS NULL
                   AND (?2 OR d.account_id = ?3)
                   AND NOT EXISTS(SELECT 1 FROM script_keys k WHERE k.device_id = d.device_id)
                 ORDER BY d.account_id <> ?3, a.username COLLATE NOCASE, d.created_at",
                &[
                    &context.org.org_id,
                    &context.org.role.is_admin(),
                    &context.account_id,
                ],
                |row| {
                    let account_id: String = row.get(4)?;
                    Ok(json!({
                        "device_id": row.get::<_, String>(0)?,
                        "name": row.get::<_, String>(1)?,
                        "platform": row.get::<_, Option<String>>(2)?,
                        "last_seen_at": row.get::<_, String>(3)?,
                        "mine": account_id == context.account_id,
                        "person": row.get::<_, String>(5)?,
                    }))
                },
            )
        })
        .await?;
    Ok(json_reply(json!({ "computers": computers })))
}

/// A link that connects another of the person's own computers.
async fn add_computer(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Extension(session): Extension<WebSession>,
) -> Reply {
    link_reply(&state, move |connection, now| {
        in_transaction(connection, |transaction| {
            sessions::still_recent(transaction, &session, now)?;
            people::create_invite(
                transaction,
                &context.org.org_id,
                &context.account_id,
                InvitePurpose::Computer,
                Some(&context.account_id),
                now,
            )
        })
    })
    .await
}

async fn remove_computer(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Extension(session): Extension<WebSession>,
    Path(device_id): Path<String>,
) -> Response {
    write(
        &state,
        move |connection, now| {
            in_transaction(connection, |transaction| {
                sessions::goes_on(transaction, &session.session_hash, now)?;
                let mine: bool = transaction
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM devices
                                       WHERE device_id = ?1 AND account_id = ?2)",
                        params![device_id, context.account_id],
                        |row| row.get(0),
                    )
                    .map_err(|_| AuthError::Internal)?;
                if !mine {
                    require_admin(transaction, &context)?;
                }
                tenancy::revoke_device_transaction(
                    transaction,
                    &context.org.org_id,
                    &device_id,
                    Some(&context.account_id),
                    &rfc3339_utc(now),
                )
            })
        },
        |()| done(),
    )
    .await
}

fn key_json(key: &people::ScriptKey) -> Value {
    json!({
        "key_id": key.key_id,
        "person": key.name,
        "label": key.label,
        "created_at": key.created_at,
        "expires_at": key.expires_at,
        "last_used_at": key.last_used_at,
    })
}

const MAX_WEB_KEYS: usize = 1000;
const KEY_OWNER_SQL: &str = "SELECT EXISTS(SELECT 1 FROM script_keys WHERE key_id = ?1 AND org_id = ?2 AND account_id = ?3)";

/// Administrators see every key; everyone else sees the keys that act as them.
async fn list_keys(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Reply {
    let owner = (!context.org.role.is_admin()).then_some(context.account_id);
    let keys = runtime(&state)?
        .read(move |connection| {
            people::list_active_keys(
                connection,
                &context.org.org_id,
                owner.as_deref(),
                MAX_WEB_KEYS,
            )
        })
        .await?;
    Ok(json_reply(json!({
        "keys": keys.iter().map(key_json).collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewKey {
    account_id: String,
    label: String,
    days: u64,
}

/// A key acts as its owner, so an administrator makes one only for themselves
/// or a workload. The server operator can make one for anybody.
async fn add_key(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Extension(session): Extension<WebSession>,
    body: Option<Json<NewKey>>,
) -> Reply {
    let Json(body) = body.ok_or(AuthError::InvalidPayload)?;
    Ok(write(
        &state,
        move |connection, now| {
            in_transaction(connection, |transaction| {
                sessions::still_recent(transaction, &session, now)?;
                require_admin(transaction, &context)?;
                if body.account_id != context.account_id
                    && !people::is_workload(transaction, &context.org.org_id, &body.account_id)?
                {
                    return Err(AuthError::Forbidden);
                }
                people::create_key(
                    transaction,
                    &context.org.org_id,
                    &body.account_id,
                    &body.label,
                    Duration::from_secs(body.days.saturating_mul(DAY_SECONDS)),
                    Some(&context.account_id),
                    now,
                )
            })
        },
        |(key, secret)| {
            let mut value = key_json(&key);
            value["key"] = json!(secret.as_str());
            json_reply(value)
        },
    )
    .await)
}

async fn remove_key(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Extension(session): Extension<WebSession>,
    Path(key_id): Path<String>,
) -> Response {
    write(
        &state,
        move |connection, now| {
            in_transaction(connection, |transaction| {
                sessions::goes_on(transaction, &session.session_hash, now)?;
                let mine: bool = transaction
                    .query_row(
                        KEY_OWNER_SQL,
                        params![key_id, context.org.org_id, context.account_id],
                        |row| row.get(0),
                    )
                    .map_err(|_| AuthError::Internal)?;
                if !mine {
                    require_admin(transaction, &context)?;
                }
                people::revoke_key(
                    transaction,
                    &context.org.org_id,
                    &key_id,
                    Some(&context.account_id),
                    now,
                )
            })
        },
        |()| done(),
    )
    .await
}

async fn list_passkeys(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Reply {
    let passkeys = runtime(&state)?
        .read(move |connection| sessions::list_passkeys(connection, &context))
        .await?;
    Ok(json_reply(json!({
        "passkeys": passkeys.iter().map(|passkey| json!({
            "passkey_id": passkey.passkey_id,
            "label": passkey.label,
            "created_at": passkey.created_at,
            "last_used_at": passkey.last_used_at,
        })).collect::<Vec<_>>(),
    })))
}

fn signed_in(session: &WebSession) -> Registrant {
    Registrant::Session(session.session_hash)
}

async fn start_passkey(
    State(state): State<AppState>,
    Extension(session): Extension<WebSession>,
) -> Reply {
    let site = site(&state).await?;
    Ok(write(
        &state,
        move |connection, now| sessions::start_registration(connection, &signed_in(&session), now),
        |start| json_reply(creation_options(&site, &start)),
    )
    .await)
}

async fn add_passkey(
    State(state): State<AppState>,
    Extension(session): Extension<WebSession>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<NewPasskeyBody>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let Json(body) = body.ok_or(AuthError::InvalidPayload)?;
    let passkey = passkeys::register(&body.passkey, &site(&state).await?)?;
    begin_session(&state, guard, move |transaction, now| {
        sessions::finish_registration_in(
            transaction,
            &signed_in(&session),
            &passkey,
            &body.label,
            now,
        )
    })
    .await
}

async fn remove_passkey(
    State(state): State<AppState>,
    Extension(session): Extension<WebSession>,
    Path(passkey_id): Path<String>,
) -> Response {
    write(
        &state,
        move |connection, now| sessions::remove_passkey(connection, &session, &passkey_id, now),
        |()| done(),
    )
    .await
}

async fn channel(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
) -> Reply {
    let (channel, head_seq, agents, reviews) = runtime(&state)?
        .read(move |connection| {
            let channel =
                crate::server::membership::channel_detail(connection, &context, &channel_id)?;
            let head_seq: i64 = connection
                .query_row(
                    "SELECT head_seq FROM channels WHERE channel_id = ?1",
                    params![channel_id],
                    |row| row.get(0),
                )
                .map_err(|_| AuthError::Internal)?;
            let agents = rows(
                connection,
                "SELECT n.name, COALESCE(u.username, u.subject), a.state
                 FROM channel_agents a
                 JOIN channel_agent_names n
                     ON n.agent_id = a.agent_id AND n.channel_id = a.channel_id
                 JOIN accounts u ON u.account_id = a.account_id
                 WHERE a.channel_id = ?1 AND n.retired_at IS NULL
                 ORDER BY n.name",
                &[&channel_id],
                |row| {
                    Ok(json!({
                        "name": row.get::<_, String>(0)?,
                        "person": row.get::<_, String>(1)?,
                        "state": row.get::<_, String>(2)?,
                    }))
                },
            )?;
            let reviews =
                crate::server::reviews::web_page(connection, &context, &channel_id, None)?;
            Ok((channel, head_seq, agents, reviews))
        })
        .await?;
    let mut value = routes::channels::access_json(&channel);
    value["head_seq"] = json!(head_seq);
    value["agents"] = json!(agents);
    value["reviews"] = reviews["reviews"].clone();
    value["reviews_next_after"] = reviews["next_after"].clone();
    Ok(json_reply(value))
}

#[derive(Deserialize)]
struct WebReviewPageQuery {
    after: Option<String>,
}

async fn channel_tasks(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    Query(query): Query<crate::server::shared_tasks::WebQuery>,
) -> Reply {
    let now = state.clock().now();
    let page = runtime(&state)?
        .read(move |connection| {
            crate::server::shared_tasks::web_page(connection, &context, &channel_id, query, now)
        })
        .await?;
    Ok(json_reply(page))
}

async fn channel_reviews(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    Query(query): Query<WebReviewPageQuery>,
) -> Reply {
    let page = runtime(&state)?
        .read(move |connection| {
            crate::server::membership::channel_detail(connection, &context, &channel_id)?;
            crate::server::reviews::web_page(
                connection,
                &context,
                &channel_id,
                query.after.as_deref(),
            )
        })
        .await?;
    Ok(json_reply(page))
}

#[derive(Deserialize)]
struct WebReviewQuery {
    pass: Option<i64>,
}

async fn channel_review(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path((channel_id, review_id)): Path<(String, String)>,
    Query(query): Query<WebReviewQuery>,
) -> Reply {
    let view = runtime(&state)?
        .read(move |connection| {
            crate::server::reviews::web_show(
                connection,
                &context,
                &channel_id,
                &review_id,
                query.pass,
            )
        })
        .await?;
    Ok(json_reply(view))
}

/// One page of messages, oldest first. Unlike the agents' feed, reading it
/// never marks a notice as delivered: a person looking is not the agent.
async fn messages(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Reply {
    let after_seq: i64 = match query.get("after_seq") {
        None => 0,
        Some(value) => value.parse().map_err(|_| AuthError::InvalidRequest)?,
    };
    let thread_id = query.get("thread_id").cloned();
    let page = runtime(&state)?
        .read(move |connection| {
            sync::events_page(
                connection,
                &context,
                &channel_id,
                after_seq,
                sync::DEFAULT_RETAINED_FROM_SEQ,
                thread_id.as_deref(),
            )
        })
        .await?;
    Ok(json_reply(json!({
        "messages": page.events.iter()
            .filter_map(|event| event.message.as_ref()
                .map(|message| sync::message_json(message, Some(event.seq))))
            .collect::<Vec<_>>(),
        "next_after_seq": page.next_after_seq,
        "visible_from_seq": page.visible_from_seq,
        "head_seq": page.head_seq,
        "retention_revision": page.retention_revision,
        "has_more": page.has_more,
    })))
}

/// `expired` is decided here: the clock of the browser may be wrong.
fn approval_json(view: &approvals::ApprovalView, now: &str) -> Value {
    json!({
        "approval_id": view.approval_id,
        "person": view.person,
        "action": view.action,
        "summary": view.summary,
        "expires_at": view.expires_at,
        "expired": view.expires_at.as_str() <= now,
        "approved": view.approved,
        "used": view.used,
    })
}

async fn list_approvals(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Reply {
    let now = rfc3339_utc(state.clock().now());
    let asked = now.clone();
    let waiting = runtime(&state)?
        .read(move |connection| {
            approvals::waiting(connection, &context.org.org_id, &context.account_id, &asked)
        })
        .await?;
    Ok(json_reply(json!({
        "approvals": waiting.iter().map(|view| approval_json(view, &now)).collect::<Vec<_>>(),
    })))
}

/// Only the person who asked may see or approve the request here.
async fn own_approval(
    state: &AppState,
    context: &AuthContext,
    approval_id: &str,
) -> Result<approvals::ApprovalView, AuthError> {
    let approval_id = approval_id.to_owned();
    let view = runtime(state)?
        .read(move |connection| approvals::view(connection, &approval_id))
        .await?;
    if view.account_id == context.account_id && view.org_id == context.org.org_id {
        Ok(view)
    } else {
        Err(AuthError::NotFound)
    }
}

async fn approval(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(approval_id): Path<String>,
) -> Reply {
    let view = own_approval(&state, &context, &approval_id).await?;
    let now = rfc3339_utc(state.clock().now());
    Ok(json_reply(approval_json(&view, &now)))
}

async fn start_approval(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(approval_id): Path<String>,
) -> Reply {
    own_approval(&state, &context, &approval_id).await?;
    let site = site(&state).await?;
    Ok(write(
        &state,
        move |connection, now| {
            sessions::new_challenge(
                connection,
                ChallengePurpose::Approve,
                Some(&context.account_id),
                Some(&approval_id),
                now,
            )
        },
        |challenge| json_reply(json!({ "challenge": challenge, "site": site.id })),
    )
    .await)
}

/// A password, or a passkey's signed answer.
#[derive(Deserialize)]
#[serde(untagged)]
enum Approval {
    Password { password: Zeroizing<String> },
    Passkey(Value),
}

async fn approve(
    State(state): State<AppState>,
    Extension(session): Extension<WebSession>,
    Path(approval_id): Path<String>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<Approval>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let context = session.context.clone();
    own_approval(&state, &context, &approval_id).await?;
    let asked = rfc3339_utc(state.clock().now());
    let answer = match body.ok_or(AuthError::InvalidPayload)?.0 {
        Approval::Password { password } => {
            let checked = check_own_password(&state, &guard, &context, password).await?;
            return Ok(write(
                &state,
                move |connection, now| {
                    sessions::approve_with_password(
                        connection,
                        &session,
                        &approval_id,
                        &checked,
                        now,
                    )
                },
                |view| json_reply(approval_json(&view, &asked)),
            )
            .await);
        }
        Approval::Passkey(answer) => answer,
    };
    let site = site(&state).await?;
    let assertion = passkeys::read_assertion(&answer, &site)?;
    Ok(write(
        &state,
        move |connection, now| {
            sessions::approve(connection, &session, &approval_id, &assertion, &site, now)
        },
        |view| json_reply(approval_json(&view, &asked)),
    )
    .await)
}

async fn fleet_projects(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Reply {
    let projects = runtime(&state)?
        .read(move |connection| fleet_cockpit::projects(connection, &context))
        .await?;
    Ok(json_reply(projects))
}

async fn fleet_project(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(project): Path<String>,
) -> Reply {
    let now = state.clock().now();
    let view = runtime(&state)?
        .read(move |connection| {
            crate::server::fleet::cockpit_snapshot(connection, &context, &project, now)
        })
        .await?;
    Ok(json_reply(view))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FleetSearch {
    query: String,
    limit: Option<usize>,
}

async fn fleet_search(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(project): Path<String>,
    Query(query): Query<FleetSearch>,
) -> Reply {
    let answer = runtime(&state)?
        .read(move |connection| {
            fleet_audit::read(
                connection,
                &context,
                fleet_audit::Request::Search {
                    query: query.query,
                    project: Some(project),
                    limit: query.limit,
                },
            )
        })
        .await?;
    Ok(json_reply(answer))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FleetPromotion {
    role: String,
    expected_revision: i64,
}

async fn fleet_promote(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(project): Path<String>,
    body: Option<Json<FleetPromotion>>,
) -> Reply {
    let promotion = body.ok_or(AuthError::InvalidPayload)?.0;
    let restore = state.restore_epoch;
    Ok(write(
        &state,
        move |connection, now| {
            crate::server::fleet::promote_deputy(
                connection,
                &context,
                &project,
                promotion.role,
                promotion.expected_revision,
                now,
                restore,
            )
        },
        json_reply,
    )
    .await)
}

async fn conversation_read(
    State(state): State<AppState>,
    Extension(session): Extension<WebSession>,
    Path(project): Path<String>,
) -> Reply {
    if !session.strong {
        return Err(AuthError::PasskeyRequired);
    }
    let context = session.context;
    let data = runtime(&state)?
        .read(move |connection| coordinator_conversation::read(connection, &context, &project))
        .await?;
    Ok(json_reply(data))
}

async fn conversation_send(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(project): Path<String>,
    body: Option<Json<coordinator_conversation::Send>>,
) -> Reply {
    let request = body.ok_or(AuthError::InvalidPayload)?.0;
    Ok(write(
        &state,
        move |connection, now| {
            coordinator_conversation::send(connection, &context, &project, request, now)
        },
        json_reply,
    )
    .await)
}

async fn instruction_preview(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(project): Path<String>,
    body: Option<Json<fleet_cockpit::Send>>,
) -> Reply {
    let request = body.ok_or(AuthError::InvalidPayload)?.0;
    let now = state.clock().now();
    let key = state.instruction_key();
    let preview = runtime(&state)?
        .read(move |connection| {
            fleet_cockpit::instruction_preview(connection, &context, &project, request, &key, now)
        })
        .await?;
    Ok(json_reply(preview))
}

async fn instruction_confirm(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(project): Path<String>,
    body: Option<Json<fleet_cockpit::ConfirmInstruction>>,
) -> Reply {
    let request = body.ok_or(AuthError::InvalidPayload)?.0;
    let key = state.instruction_key();
    let org = context.org.org_id.clone();
    let hints = state.stream();
    Ok(write(
        &state,
        move |connection, now| {
            fleet_cockpit::instruction_confirm(connection, &context, &project, request, &key, now)
        },
        move |value| publish_fleet_delivery(&hints, &org, value),
    )
    .await)
}

fn publish_fleet_delivery(hints: &stream::StreamHub, org: &str, value: Value) -> Response {
    if value["replayed"] == false
        && let (Some(channel), Some(seq), Some(generation)) = (
            value["channel_id"].as_str(),
            value["seq"].as_i64(),
            value["generation"].as_i64(),
        )
    {
        hints.publish_hint(org, channel, seq, generation);
    }
    json_reply(value)
}

async fn fleet_send(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(project): Path<String>,
    body: Option<Json<fleet_cockpit::Send>>,
) -> Reply {
    let request = body.ok_or(AuthError::InvalidPayload)?.0;
    let hints = state.stream();
    let org = context.org.org_id.clone();
    Ok(write(
        &state,
        move |connection, now| fleet_cockpit::send(connection, &context, &project, request, now),
        move |value| publish_fleet_delivery(&hints, &org, value),
    )
    .await)
}

async fn action_approval(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Reply {
    let now = state.clock().now();
    let result = runtime(&state)?
        .read(move |connection| {
            let request = action_approvals::required(connection, &id)?;
            action_approvals::authorize(
                connection,
                &request,
                &context.org.org_id,
                &context.account_id,
            )?;
            action_approvals::view(connection, &request, now)
        })
        .await?;
    Ok(json_reply(result))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionChoice {
    decision: Decision,
}

async fn start_action_approval(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(id): Path<String>,
    body: Option<Json<ActionChoice>>,
) -> Reply {
    let choice = body.ok_or(AuthError::InvalidPayload)?.0;
    let site = site(&state).await?;
    Ok(write(
        &state,
        move |connection, now| {
            let request = action_approvals::required(connection, &id)?;
            action_approvals::authorize(
                connection,
                &request,
                &context.org.org_id,
                &context.account_id,
            )?;
            action_approvals::open_channel(connection, &request)?;
            request.ensure_pending_time(now)?;
            sessions::new_challenge(
                connection,
                ChallengePurpose::Approve,
                Some(&context.account_id),
                Some(&request.challenge_subject(choice.decision)),
                now,
            )
        },
        |challenge| json_reply(json!({"challenge":challenge,"site":site.id})),
    )
    .await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionAnswer {
    decision: Decision,
    proof: Approval,
}

async fn decide_action(
    State(state): State<AppState>,
    Extension(session): Extension<WebSession>,
    Path(id): Path<String>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Option<Json<ActionAnswer>>,
) -> Reply {
    let guard = Guard::check(&state, &extensions, &headers)?;
    let context = session.context.clone();
    let runtime = runtime(&state)?;
    let directory = runtime
        .database
        .parent()
        .ok_or(AuthError::Internal)?
        .to_path_buf();
    let request_id = id.clone();
    let checked_context = context.clone();
    runtime
        .read(move |connection| {
            let request = action_approvals::required(connection, &request_id)?;
            action_approvals::authorize(
                connection,
                &request,
                &checked_context.org.org_id,
                &checked_context.account_id,
            )
        })
        .await?;
    let answer = body.ok_or(AuthError::InvalidPayload)?.0;
    let proof = match answer.proof {
        Approval::Password { password } => {
            let checked = check_own_password(&state, &guard, &context, password).await?;
            Ok(checked)
        }
        Approval::Passkey(proof) => {
            let site = site(&state).await?;
            let assertion = passkeys::read_assertion(&proof, &site)?;
            Err((assertion, site))
        }
    };
    Ok(write(
        &state,
        move |connection, now| {
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| AuthError::Internal)?;
            let request = action_approvals::required(&tx, &id)?;
            action_approvals::authorize(&tx, &request, &context.org.org_id, &context.account_id)?;
            let method = match proof {
                Ok(checked) => {
                    sessions::verify_approval_password(&tx, &session, &checked, now)?;
                    action_approvals::Method::Password
                }
                Err((assertion, site)) => {
                    sessions::verify_approval_passkey(
                        &tx,
                        &session,
                        &request.challenge_subject(answer.decision),
                        &assertion,
                        &site,
                        now,
                    )?;
                    action_approvals::Method::Passkey
                }
            };
            let result = action_approvals::decide(
                &tx,
                &request,
                &context.account_id,
                answer.decision,
                method,
                &directory,
                now,
            )?;
            tx.commit().map_err(|_| AuthError::Internal)?;
            Ok(result)
        },
        json_reply,
    )
    .await)
}

struct Live {
    _open: stream::OpenStream,
    state: AppState,
    session: WebSession,
    receiver: tokio::sync::broadcast::Receiver<stream::Hint>,
    stopping: tokio::sync::watch::Receiver<bool>,
    checked: Instant,
    /// Channels this person could not see when last asked.
    hidden: HashSet<String>,
}

/// Tell the page which channel changed. It carries no message text; the page
/// then reads the channel through the normal checks.
async fn live(
    State(state): State<AppState>,
    Extension(session): Extension<WebSession>,
) -> Response {
    let Some(open) = state.stream().open(&session.context.account_id) else {
        return AuthError::TooManyAttempts.into_response();
    };
    let mut live = Live {
        _open: open,
        receiver: state.stream().subscribe(&session.context.org.org_id),
        stopping: state.stream().stopping(),
        state,
        session,
        checked: Instant::now(),
        hidden: HashSet::new(),
    };
    // The response is only read while the browser takes data. A task of its own
    // notices one that stopped, and gives its place back.
    let (sender, events) = tokio::sync::mpsc::channel(4);
    let mut stopping = live.stopping.clone();
    tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                () = sender.closed() => break,
                event = next_event(&mut live) => event,
            };
            let Some(event) = event else { break };
            if !deliver(&sender, Ok::<_, Infallible>(event), &mut stopping).await {
                break;
            }
        }
    });
    let events = futures_util::stream::unfold(events, |mut events| async move {
        Some((events.recv().await?, events))
    });
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Hand one event to the connection. `false` when it must end: the browser
/// stopped reading, or the server is stopping and waits for nobody.
async fn deliver<T>(
    sender: &tokio::sync::mpsc::Sender<T>,
    event: T,
    stopping: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        _ = stopping.wait_for(|stopping| *stopping) => false,
        sent = tokio::time::timeout(stream::SEND_TIMEOUT, sender.send(event)) => {
            matches!(sent, Ok(Ok(())))
        }
    }
}

/// The next thing to tell the page, or `None` when the connection must end.
async fn next_event(live: &mut Live) -> Option<Event> {
    loop {
        // A quiet feed wakes only to ask whether the sign-in is still good.
        let quiet = stream::REAUTH_INTERVAL.saturating_sub(live.checked.elapsed());
        let hint = tokio::select! {
            _ = live.stopping.wait_for(|stopping| *stopping) => return None,
            hint = tokio::time::timeout(quiet, live.receiver.recv()) => hint,
        };
        if live.state.readiness() != Readiness::Ready {
            return None;
        }
        // Falling behind loses nothing: the page reloads what it shows. What was
        // missed may be a sign-out or a new channel, so both are read again.
        let behind = matches!(hint, Ok(Err(RecvError::Lagged(_))));
        let mut channel = match hint {
            Ok(Ok(hint)) if hint.org_id == live.session.context.org.org_id => {
                if hint.members_changed {
                    live.hidden.clear();
                }
                Some(hint.channel_id)
            }
            Ok(Ok(_) | Err(RecvError::Lagged(_))) | Err(_) => None,
            Ok(Err(RecvError::Closed)) => return None,
        };
        if behind || live.checked.elapsed() >= stream::REAUTH_INTERVAL {
            live.hidden.clear();
        } else {
            // Most hints of a busy organisation are about channels this person
            // is not in; asking the database once about each is enough.
            channel = channel.filter(|channel| !live.hidden.contains(channel));
            if channel.is_none() {
                continue;
            }
        }
        live.checked = Instant::now();
        let visible = still_visible(live, channel.clone()).await?;
        if behind {
            return Some(Event::default().event("reload").data("{}"));
        }
        if let Some(channel_id) = channel {
            if visible {
                let data = json!({ "channel_id": channel_id }).to_string();
                return Some(Event::default().event("channel").data(data));
            }
            live.hidden.insert(channel_id);
        }
    }
}

/// `None` ends the feed because the session ended; `Some(false)` means this
/// channel is not the person's to see.
async fn still_visible(live: &Live, channel_id: Option<String>) -> Option<bool> {
    let runtime = live.state.auth()?;
    let hash = live.session.session_hash;
    let now = live.state.clock().now();
    runtime
        .read(move |connection| {
            let session = sessions::lookup_hash(connection, &hash, now)?;
            Ok(channel_id.is_none_or(|channel_id| {
                crate::server::membership::channel_detail(connection, &session.context, &channel_id)
                    .is_ok()
            }))
        })
        .await
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A browser that stopped reading must not hold up a server that stops.
    #[tokio::test]
    async fn a_stopping_server_does_not_wait_for_a_slow_browser() {
        let (stop, mut stopping) = tokio::sync::watch::channel(false);
        let (sender, mut events) = tokio::sync::mpsc::channel(1);
        assert!(deliver(&sender, 1, &mut stopping).await);
        let started = Instant::now();
        let waiting = tokio::spawn(async move { deliver(&sender, 2, &mut stopping).await });
        tokio::task::yield_now().await;
        stop.send(true).expect("stop");
        assert!(!waiting.await.expect("deliver"));
        assert!(started.elapsed() < stream::SEND_TIMEOUT / 2);
        assert_eq!(events.recv().await, Some(1));
        assert_eq!(events.recv().await, None);
    }

    /// What a page missed may be the end of its own session. It asks before it
    /// says anything, and ends when nobody can vouch for the session.
    #[tokio::test]
    async fn a_page_that_fell_behind_asks_about_its_session_first() {
        use crate::server::context::{OrgContext, OrgKind, OrgRole};
        let context = crate::server::context::AuthContext {
            account_id: "account".to_owned(),
            device_id: "device".to_owned(),
            credential_id: "credential".to_owned(),
            token_hash: None,
            expires_at: String::new(),
            org: OrgContext {
                org_id: "org".to_owned(),
                name: "Synthetic".to_owned(),
                role: OrgRole::Member,
                kind: OrgKind::Human,
            },
        };
        let state = AppState::new(
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            1,
            std::sync::Arc::new(crate::server::SystemClock),
        );
        state
            .writer_up()
            .store(true, std::sync::atomic::Ordering::SeqCst);
        state.set_ready();
        assert_eq!(state.readiness(), Readiness::Ready);
        let mut live = Live {
            _open: state.stream().open("account").expect("open"),
            receiver: state.stream().subscribe("org"),
            stopping: state.stream().stopping(),
            state: state.clone(),
            session: WebSession::unknown(context),
            checked: Instant::now(),
            hidden: HashSet::from(["channel".to_owned()]),
        };
        for seq in 0..=stream::HINT_CAPACITY as i64 {
            state.stream().publish_hint("org", "channel", seq, 1);
        }
        assert!(next_event(&mut live).await.is_none());
        assert!(live.hidden.is_empty(), "it may see new channels now");
    }

    #[test]
    fn cycle47_web_api_people_and_key_owner_plans() {
        let mut connection = rusqlite::Connection::open_in_memory().expect("db");
        crate::server::migrate::run(&mut connection).expect("migrate");

        let people_plan: String = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {LIST_PEOPLE_SQL}"))
            .unwrap()
            .query_map(params!["org-1"], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            people_plan.contains("devices_by_account")
                && !people_plan.contains("device_org_grants_by_org"),
            "LIST_PEOPLE_SQL must drive via devices_by_account:\n{people_plan}"
        );

        let key_owner_plan: String = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {KEY_OWNER_SQL}"))
            .unwrap()
            .query_map(params!["key-1", "org-1", "acc-1"], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            key_owner_plan.contains("sqlite_autoindex_script_keys_1")
                && !key_owner_plan.contains("SCAN script_keys"),
            "KEY_OWNER_SQL must probe script_keys PK:\n{key_owner_plan}"
        );
    }
}
