//! Invitation creation, preview and redemption (F-021).
//!
//! The invite secret is parsed into a zeroizing buffer, never logged and never
//! echoed in an error. Preview performs no writes. Creation and redemption run
//! through the single writer in one transaction.

use crate::server::AppState;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::http::writer_error_response;
use crate::server::invitations;
use crate::server::membership::{self, CreateInvitationInput, InvitationMetadata};
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use zeroize::Zeroizing;

pub async fn create_invitation(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_create_invitation(&value) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let Some(public_origin) = runtime.public_origin().await else {
        return AuthError::Unavailable.into_response();
    };
    let receiver =
        match runtime
            .writer
            .try_create_invitation(context, channel_id, input, public_origin)
        {
            Ok(receiver) => receiver,
            Err(error) => return writer_error_response(error),
        };
    match receiver.await {
        Ok(Ok(created)) => (
            StatusCode::CREATED,
            Json(json!({
                "invite_id": created.invite_id,
                "invite": created.invite,
                "expires_at": created.expires_at,
            })),
        )
            .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn join_preview(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let (invite_id, secret) = match parse_invite(&value) {
        Ok(parsed) => parsed,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let database = runtime.database.clone();
    let public_origin = runtime.public_origin().await;
    let now = state.clock().now();
    let result = tokio::task::spawn_blocking(move || {
        let connection =
            crate::server::db::open_reader(&database).map_err(|_| AuthError::Internal)?;
        membership::preview(
            &connection,
            &context,
            &invite_id,
            secret.as_str(),
            public_origin.as_deref(),
            now,
        )
    })
    .await;
    match result {
        Ok(Ok(preview)) => Json(json!({
            "origin": preview.origin,
            "org_id": preview.org_id,
            "org_name": preview.org_name,
            "channel_id": preview.channel_id,
            "channel_name": preview.channel_name,
            "display_name": preview.display_name,
            "inviter_account_id": preview.inviter_account_id,
            "offered_agent": preview.offered_agent,
            "history_policy": preview.history_policy.as_str(),
            "visible_from_seq": preview.visible_from_seq,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn redeem(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let (invite_id, secret) = match parse_invite(&value) {
        Ok(parsed) => parsed,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime
        .writer
        .try_redeem_invitation(context, invite_id, secret)
    {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => (
            StatusCode::OK,
            Json(crate::server::routes::channels::membership_json(&result)),
        )
            .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn list_invitations(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let database = runtime.database.clone();
    let result = tokio::task::spawn_blocking(move || {
        let connection =
            crate::server::db::open_reader(&database).map_err(|_| AuthError::Internal)?;
        membership::list_invitations(&connection, &context, &channel_id)
    })
    .await;
    match result {
        Ok(Ok(invitations)) => Json(json!({
            "invitations": invitations.iter().map(invitation_json).collect::<Vec<_>>(),
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

fn invitation_json(invitation: &InvitationMetadata) -> Value {
    json!({
        "invite_id": invitation.invite_id,
        "intended_account_id": invitation.intended_account_id,
        "reserved_agent_name": invitation.reserved_agent_name,
        "state": invitation.state.as_str(),
        "expires_at": invitation.expires_at,
    })
}

fn parse_create_invitation(value: &Value) -> Result<CreateInvitationInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "intended_account_id" | "agent_name"))
    {
        return Err(AuthError::InvalidPayload);
    }
    let intended_account_id = object
        .get("intended_account_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    if uuid::Uuid::parse_str(intended_account_id).is_err() {
        return Err(AuthError::InvalidPayload);
    }
    let agent_name = object
        .get("agent_name")
        .and_then(Value::as_str)
        .ok_or(AuthError::InvalidPayload)?;
    if !crate::names::is_valid_short_name(agent_name) {
        return Err(AuthError::InvalidName);
    }
    Ok(CreateInvitationInput {
        intended_account_id: intended_account_id.to_owned(),
        agent_name: agent_name.to_owned(),
    })
}

/// Parse `{invite_id, secret}`. A malformed ID or secret is the uniform
/// `invite_not_found`, never a distinguishing 400. The secret is kept in a
/// zeroizing buffer for its whole lifetime.
fn parse_invite(value: &Value) -> Result<(String, Zeroizing<String>), AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "invite_id" | "secret"))
    {
        return Err(AuthError::InvalidPayload);
    }
    let invite_id = object
        .get("invite_id")
        .and_then(Value::as_str)
        .ok_or(AuthError::InviteNotFound)?;
    if uuid::Uuid::parse_str(invite_id).is_err() {
        return Err(AuthError::InviteNotFound);
    }
    let secret = object
        .get("secret")
        .and_then(Value::as_str)
        .ok_or(AuthError::InviteNotFound)?;
    if !invitations::is_well_formed_secret(secret) {
        return Err(AuthError::InviteNotFound);
    }
    Ok((invite_id.to_owned(), Zeroizing::new(secret.to_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret() -> String {
        invitations::generate_secret().to_string()
    }

    #[test]
    fn create_invitation_requires_an_account_and_a_valid_name() {
        let account = uuid::Uuid::new_v4().to_string();
        let input = parse_create_invitation(&json!({
            "intended_account_id": account,
            "agent_name": "infra",
        }))
        .expect("valid");
        assert_eq!(input.agent_name, "infra");

        for body in [
            json!({"intended_account_id": "not-a-uuid", "agent_name": "infra"}),
            json!({"intended_account_id": account, "agent_name": "Infra"}),
            json!({"intended_account_id": account}),
            json!({"agent_name": "infra"}),
            json!({"intended_account_id": account, "agent_name": "infra", "account_id": "forged"}),
            json!({"intended_account_id": account, "agent_name": "infra", "org_id": "forged"}),
        ] {
            let error = parse_create_invitation(&body).unwrap_err();
            assert!(
                matches!(error, AuthError::InvalidPayload | AuthError::InvalidName),
                "{body}: {error:?}"
            );
        }
    }

    #[test]
    fn invite_bodies_reject_identity_fields_and_malformed_secrets() {
        let invite_id = uuid::Uuid::new_v4().to_string();
        let secret = secret();
        let parsed =
            parse_invite(&json!({"invite_id": invite_id, "secret": secret})).expect("valid");
        assert_eq!(parsed.0, invite_id);
        assert_eq!(*parsed.1, secret);
        for body in [
            json!({"invite_id": "not-a-uuid", "secret": secret}),
            json!({"invite_id": invite_id, "secret": "short"}),
            json!({"invite_id": invite_id}),
            json!({"secret": secret}),
            json!({"invite_id": invite_id, "secret": secret, "account_id": "forged"}),
            json!({"invite_id": invite_id, "secret": secret, "org_id": "forged"}),
        ] {
            let error = parse_invite(&body).unwrap_err();
            assert!(
                matches!(error, AuthError::InvalidPayload | AuthError::InviteNotFound),
                "{body}: {error:?}"
            );
        }
    }
}
