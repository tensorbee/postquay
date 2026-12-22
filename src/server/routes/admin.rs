//! Administrator operations for organisation members and devices (F-020).
//!
//! Every handler takes the `AuthContext` from the tenant extractor. Body-supplied
//! `account_id`, `device_id`, `org_id`, `role` or `kind` for the caller is
//! rejected; the target IDs in the path are validated and resolved with
//! `org_id = ctx.org_id`, so another organisation's ID is the uniform 404.
//! Mutations go through the single writer, one `BEGIN IMMEDIATE` transaction.

use crate::server::AppState;
use crate::server::context::{AuthContext, MembershipState, OrgKind, OrgRole};
use crate::server::error::AuthError;
use crate::server::http::writer_error_response;
use crate::server::tenancy::{
    self, AddMemberInput, AddMemberTarget, MAX_MEMBER_PAGE, MemberRecord,
};
use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::collections::HashMap;

pub async fn list_members(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let limit = match parse_limit(&query) {
        Ok(limit) => limit,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let database = runtime.database.clone();
    let result = tokio::task::spawn_blocking(move || {
        let connection =
            crate::server::db::open_reader(&database).map_err(|_| AuthError::Internal)?;
        tenancy::list_members(&connection, &context, limit)
    })
    .await;
    match result {
        Ok(Ok(members)) => Json(json!({
            "members": members.iter().map(member_json).collect::<Vec<_>>(),
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn add_member(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    payload: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_add_member(&value) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_add_member(context, input) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(member)) => (StatusCode::CREATED, Json(member_json(&member))).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn patch_member(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(account_id): Path<String>,
    payload: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if uuid::Uuid::parse_str(&account_id).is_err() {
        return AuthError::InvalidPayload.into_response();
    }
    let value = match payload {
        Ok(Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let (role, state_change) = match parse_patch_member(&value) {
        Ok(parsed) => parsed,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime
        .writer
        .try_patch_member(context, account_id, role, state_change)
    {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(member)) => Json(member_json(&member)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn delete_member(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(account_id): Path<String>,
) -> Response {
    if uuid::Uuid::parse_str(&account_id).is_err() {
        return AuthError::InvalidPayload.into_response();
    }
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_delete_member(context, account_id) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

pub async fn revoke_device(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(device_id): Path<String>,
) -> Response {
    if uuid::Uuid::parse_str(&device_id).is_err() {
        return AuthError::InvalidPayload.into_response();
    }
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let receiver = match runtime.writer.try_revoke_device(context, device_id) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

fn member_json(member: &MemberRecord) -> Value {
    json!({
        "account_id": member.account_id,
        "role": member.role.as_str(),
        "kind": member.kind.as_str(),
        "state": member.state.as_str(),
        "created_at": member.created_at,
    })
}

fn parse_limit(query: &HashMap<String, String>) -> Result<usize, AuthError> {
    for key in query.keys() {
        if key != "limit" {
            return Err(AuthError::InvalidRequest);
        }
    }
    let Some(value) = query.get("limit") else {
        return Ok(MAX_MEMBER_PAGE);
    };
    let limit: usize = value.parse().map_err(|_| AuthError::InvalidRequest)?;
    if limit == 0 || limit > MAX_MEMBER_PAGE {
        return Err(AuthError::InvalidRequest);
    }
    Ok(limit)
}

fn parse_add_member(value: &Value) -> Result<AddMemberInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    let allowed = ["role", "kind", "account_id", "issuer", "subject"];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(AuthError::InvalidPayload);
    }

    let role = object
        .get("role")
        .and_then(Value::as_str)
        .and_then(OrgRole::parse)
        .ok_or(AuthError::InvalidPayload)?;
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .and_then(OrgKind::parse)
        .ok_or(AuthError::InvalidPayload)?;

    let account_id = object.get("account_id").and_then(Value::as_str);
    let issuer = object.get("issuer").and_then(Value::as_str);
    let subject = object.get("subject").and_then(Value::as_str);

    let target = match (account_id, issuer, subject) {
        (Some(account_id), None, None) => {
            if uuid::Uuid::parse_str(account_id).is_err() {
                return Err(AuthError::InvalidPayload);
            }
            AddMemberTarget::AccountId(account_id.to_owned())
        }
        (None, Some(issuer), Some(subject)) => {
            if !valid_identity_text(issuer, 512) || !valid_identity_text(subject, 256) {
                return Err(AuthError::InvalidPayload);
            }
            AddMemberTarget::Identity {
                issuer: issuer.to_owned(),
                subject: subject.to_owned(),
            }
        }
        _ => return Err(AuthError::InvalidPayload),
    };

    Ok(AddMemberInput { role, kind, target })
}

fn parse_patch_member(
    value: &Value,
) -> Result<(Option<OrgRole>, Option<MembershipState>), AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    let allowed = ["role", "state"];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(AuthError::InvalidPayload);
    }
    if object.is_empty() {
        return Err(AuthError::InvalidPayload);
    }
    let role = match object.get("role") {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .and_then(OrgRole::parse)
                .ok_or(AuthError::InvalidPayload)?,
        ),
    };
    let state = match object.get("state") {
        None => None,
        Some(value) => {
            let state = value
                .as_str()
                .and_then(MembershipState::parse)
                .ok_or(AuthError::InvalidPayload)?;
            // Removal is the DELETE path; PATCH toggles active and disabled.
            if state == MembershipState::Removed {
                return Err(AuthError::InvalidPayload);
            }
            Some(state)
        }
    };
    Ok((role, state))
}

fn valid_identity_text(value: &str, maximum: usize) -> bool {
    !value.trim().is_empty() && value.len() <= maximum && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_member_accepts_exactly_one_target_shape() {
        let input = parse_add_member(&json!({
            "role": "member",
            "kind": "human",
            "account_id": "00000000-0000-4000-8000-000000000001",
        }))
        .expect("account id");
        assert_eq!(
            input.target,
            AddMemberTarget::AccountId("00000000-0000-4000-8000-000000000001".to_owned())
        );

        let input = parse_add_member(&json!({
            "role": "admin",
            "kind": "workload",
            "issuer": "https://id.example.test",
            "subject": "subject-2",
        }))
        .expect("identity");
        assert_eq!(
            input.target,
            AddMemberTarget::Identity {
                issuer: "https://id.example.test".to_owned(),
                subject: "subject-2".to_owned(),
            }
        );

        for body in [
            json!({"role": "member", "kind": "human"}),
            json!({"role": "member", "kind": "human", "account_id": "00000000-0000-4000-8000-000000000001", "issuer": "https://id.example.test", "subject": "s"}),
            json!({"role": "member", "kind": "human", "issuer": "https://id.example.test"}),
            json!({"role": "owner", "kind": "human", "account_id": "00000000-0000-4000-8000-000000000001"}),
            json!({"role": "member", "kind": "robot", "account_id": "00000000-0000-4000-8000-000000000001"}),
            json!({"role": "member", "kind": "human", "account_id": "not-a-uuid"}),
            json!({"role": "member", "kind": "human", "account_id": "00000000-0000-4000-8000-000000000001", "org_id": "forged"}),
        ] {
            assert_eq!(
                parse_add_member(&body).unwrap_err(),
                AuthError::InvalidPayload,
                "{body}"
            );
        }
    }

    #[test]
    fn patch_member_rejects_identity_fields_and_removal() {
        assert_eq!(
            parse_patch_member(&json!({"role": "member"})).expect("role"),
            (Some(OrgRole::Member), None)
        );
        assert_eq!(
            parse_patch_member(&json!({"state": "disabled"})).expect("state"),
            (None, Some(MembershipState::Disabled))
        );
        for body in [
            json!({}),
            json!({"role": "owner"}),
            json!({"state": "removed"}),
            json!({"org_id": "forged"}),
            json!({"account_id": "forged"}),
        ] {
            assert_eq!(
                parse_patch_member(&body).unwrap_err(),
                AuthError::InvalidPayload,
                "{body}"
            );
        }
    }

    #[test]
    fn the_member_page_limit_is_bounded() {
        assert_eq!(
            parse_limit(&HashMap::new()).expect("default"),
            MAX_MEMBER_PAGE
        );
        let mut query = HashMap::new();
        query.insert("limit".to_owned(), "10".to_owned());
        assert_eq!(parse_limit(&query).expect("ten"), 10);
        for value in ["0", "201", "many"] {
            query.insert("limit".to_owned(), value.to_owned());
            assert_eq!(parse_limit(&query).unwrap_err(), AuthError::InvalidRequest);
        }
        query.clear();
        query.insert("page".to_owned(), "1".to_owned());
        assert_eq!(parse_limit(&query).unwrap_err(), AuthError::InvalidRequest);
    }
}
