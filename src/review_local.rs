//! Local review operations in the daemon's approved binding.
use crate::{
    bindings::Context,
    domain::ErrorBody,
    messages::{self, MessageAttribution},
    review::{self, Actor, ResolvedRequest},
    session::Grant,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path, time::SystemTime};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub review_id: String,
    pub pass: Option<i64>,
}

fn unavailable() -> ErrorBody {
    ErrorBody::new(
        "not_found",
        false,
        "That review or reviewer is unavailable in this channel.",
    )
}

pub fn error(error: review::Error) -> ErrorBody {
    match error {
        review::Error::Invalid => ErrorBody::invalid_payload(),
        review::Error::Unavailable => unavailable(),
        review::Error::TargetUnavailable => ErrorBody::new(
            "target_unavailable",
            false,
            "This target is unavailable or stale. Check Git or request a new pass.",
        ),
        review::Error::StalePass => ErrorBody::new(
            "stale_revision",
            false,
            "The current review pass changed. Refresh before recording another action.",
        ),
        review::Error::Conflict => ErrorBody::new(
            "operation_conflict",
            false,
            "This operation ID already has a different request.",
        ),
        review::Error::Store => ErrorBody::new(
            "journal_error",
            true,
            "The daemon could not access the review journal.",
        ),
    }
}

fn storage(_: rusqlite::Error) -> ErrorBody {
    error(review::Error::Store)
}

fn actor<'a>(context: &'a Context, grant: &'a Grant) -> Actor<'a> {
    Actor {
        channel: &context.channel_id,
        agent: &context.agent_id,
        device: &grant.device_id,
        label: &grant.agent,
        visible_from: 1,
    }
}

fn attribution(grant: &Grant) -> MessageAttribution {
    MessageAttribution {
        agent_name: grant.agent.clone(),
        account_id: grant.account_id.clone(),
        username: grant.username.clone(),
        hostname: grant.hostname.clone(),
        device_id: grant.device_id.clone(),
        session_id: grant.session_id.clone(),
    }
}

pub fn request(
    db: &mut Connection,
    context: &Context,
    grant: &Grant,
    input: review::Request,
) -> Result<Value, ErrorBody> {
    if context.remote_channel_id.is_some() || !input.target.valid(false) {
        return Err(ErrorBody::invalid_payload());
    }
    let actor = actor(context, grant);
    let root = Path::new(&context.root);
    let fingerprint = input
        .target
        .working_tree
        .as_ref()
        .and_then(|_| input.target.fingerprint(root));
    let now = crate::server::events::rfc3339_utc(SystemTime::now());
    let tx = db.transaction().map_err(storage)?;
    let reviewer: String = tx
        .query_row(
            "SELECT agent_id FROM memberships WHERE channel_id = ?1 AND display_name = ?2",
            params![actor.channel, input.reviewer],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?
        .ok_or_else(unavailable)?;
    if let Some(task) = &input.task_id {
        let task = Uuid::parse_str(task)
            .map_err(|_| ErrorBody::invalid_payload())?
            .to_string();
        let visible: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE channel_id = ?1 AND task_id = ?2)",
                params![actor.channel, task],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if !visible {
            return Err(unavailable());
        }
    }
    let resolved = ResolvedRequest {
        reviewer_id: &reviewer,
        visibility: 1,
        now: &now,
        origin_binding: Some(&context.binding),
        fingerprint: fingerprint.as_deref(),
    };
    let mut receipt = review::request(&tx, &actor, &input, &resolved).map_err(error)?;
    tx.commit().map_err(storage)?;
    // The ordinary inbox has a durable idempotent operation of its own. A
    // retry after either commit converges on the same review and notice.
    let review_id = receipt["review_id"].as_str().expect("local review receipt");
    let fields = json!({
        "kind": "question",
        "operation_id": review_id,
        "to": input.reviewer,
        "subject": format!("Review requested {review_id}"),
        "body": format!("Review {review_id}, pass 1. Use postquay agent review show --id {review_id} --json."),
    });
    let sent = messages::send(
        db,
        context,
        &attribution(grant),
        fields.as_object().expect("notice fields"),
    )?;
    let thread = sent["thread_id"]
        .as_str()
        .or_else(|| sent["message_id"].as_str())
        .ok_or_else(|| error(review::Error::Store))?;
    db.execute(
        "UPDATE review_passes SET thread_id = ?3 WHERE channel_id = ?1 AND review_id = ?2 AND pass = 1",
        params![actor.channel, review_id, thread],
    ).map_err(storage)?;
    receipt["thread_id"] = json!(thread);
    Ok(receipt)
}

pub fn target_state(view: &Value, checkout: &Path, origin_root: Option<&Path>) -> &'static str {
    let Ok(target) =
        serde_json::from_value::<crate::review_target::Target>(view["target"]["revision"].clone())
    else {
        return "target_unavailable";
    };
    if target.working_tree.is_none() {
        return if target.commits_available(checkout) {
            "available"
        } else {
            "target_unavailable"
        };
    }
    let Some(origin_root) = origin_root else {
        return "target_unavailable";
    };
    if !target.commits_available(origin_root) {
        return "target_unavailable";
    }
    if target.fingerprint(origin_root).as_deref() == view["target"]["fingerprint"].as_str() {
        "available"
    } else {
        "target_stale"
    }
}

pub fn show(
    db: &Connection,
    context: &Context,
    grant: &Grant,
    query: Query,
) -> Result<Value, ErrorBody> {
    let id = Uuid::parse_str(&query.review_id).map_err(|_| ErrorBody::invalid_payload())?;
    scoped_show(db, context, &actor(context, grant), id, query.pass)
}

fn scoped_show(
    db: &Connection,
    context: &Context,
    actor: &Actor<'_>,
    id: Uuid,
    pass: Option<i64>,
) -> Result<Value, ErrorBody> {
    let mut view = review::show(db, actor, id, pass).map_err(error)?;
    let root: Option<String> = if let Some(binding) = view["target"]["origin_binding"].as_str() {
        db.query_row(
            "SELECT canonical_root FROM bindings WHERE channel_id = ?1 AND binding_id = ?2 AND enabled = 1",
            params![context.channel_id, binding],
            |row| row.get(0),
        ).optional().map_err(storage)?
    } else {
        None
    };
    view["target_state"] = json!(target_state(
        &view,
        Path::new(&context.root),
        root.as_deref().map(Path::new)
    ));
    if view["target_state"] != "available" && view["verdict"].is_null() {
        view["status"] = json!("blocked");
    }
    if let Some(task) = view["task_id"].as_str() {
        let available = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE channel_id = ?1 AND task_id = ?2)",
                params![context.channel_id, task],
                |row| row.get::<_, bool>(0),
            )
            .map_err(storage)?;
        if !available {
            view["task_id"] = Value::Null;
            view["task_reference"] = json!("unavailable");
        }
    }
    Ok(view)
}

pub fn mutate(
    db: &mut Connection,
    context: &Context,
    grant: &Grant,
    input: review::mutations::Mutation,
) -> Result<Value, ErrorBody> {
    use review::mutations::{Action, Observation};
    let actor = actor(context, grant);
    let id = Uuid::parse_str(&input.review_id).map_err(|_| ErrorBody::invalid_payload())?;
    let view = show(
        db,
        context,
        grant,
        Query {
            review_id: id.to_string(),
            pass: Some(input.pass),
        },
    )?;
    let root = Path::new(&context.root);
    let fingerprint = match &input.action {
        Action::Rerequest { target, .. } if target.working_tree.is_some() => {
            target.fingerprint(root)
        }
        _ => None,
    };
    let observation = Observation {
        now: &crate::server::events::rfc3339_utc(SystemTime::now()),
        origin_binding: Some(&context.binding),
        fingerprint: fingerprint.as_deref(),
        available: view["target_state"] == "available",
    };
    let tx = db.transaction().map_err(storage)?;
    let mut receipt =
        review::mutations::mutate(&tx, &actor, &input, &observation).map_err(error)?;
    tx.commit().map_err(storage)?;
    if matches!(input.action, Action::Rerequest { .. }) {
        let notice = receipt["notice_id"]
            .as_str()
            .ok_or_else(|| error(review::Error::Store))?;
        let pass = receipt["pass"]
            .as_i64()
            .ok_or_else(|| error(review::Error::Store))?;
        let thread = rereview_notice(db, context, grant, &view, id, pass, notice)?;
        db.execute(
            "UPDATE review_passes SET thread_id = ?4 WHERE channel_id = ?1 AND review_id = ?2 AND pass = ?3",
            params![actor.channel, id.to_string(), pass, thread],
        ).map_err(storage)?;
        receipt["thread_id"] = json!(thread);
    }
    Ok(receipt)
}

fn rereview_notice(
    db: &mut Connection,
    context: &Context,
    grant: &Grant,
    view: &Value,
    id: Uuid,
    pass: i64,
    notice: &str,
) -> Result<String, ErrorBody> {
    match messages::receipt(db, context, notice) {
        Ok(receipt) => {
            return receipt["thread_id"]
                .as_str()
                .or_else(|| view["thread_id"].as_str())
                .or_else(|| receipt["message_id"].as_str())
                .map(str::to_owned)
                .ok_or_else(|| error(review::Error::Store));
        }
        Err(error) if error.code == "unknown_receipt" => {}
        Err(error) => return Err(error),
    }
    let attribution = attribution(grant);
    let body = format!(
        "Re-review requested for review {id}, pass {pass}. Use postquay agent review show --id {id} --pass {pass} --json."
    );
    if let Some(parent) = view["thread_id"].as_str() {
        let fields = json!({
            "kind": "clarification", "operation_id": notice, "parent_id": parent, "body": body,
        });
        match messages::reply(
            db,
            context,
            &attribution,
            fields.as_object().expect("notice fields"),
        ) {
            Ok(_) => return Ok(parent.to_owned()),
            Err(error) if matches!(error.code, "thread_resolved" | "invalid_parent") => {}
            Err(error) => return Err(error),
        }
    }
    let recipient: String = db
        .query_row(
            "SELECT display_name FROM memberships WHERE channel_id = ?1 AND agent_id = ?2",
            params![context.channel_id, view["reviewer_id"].as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?
        .ok_or_else(unavailable)?;
    let fields = json!({
        "kind": "question", "operation_id": notice, "to": recipient,
        "subject": format!("Re-review requested {id}"), "body": body,
    });
    let sent = messages::send(
        db,
        context,
        &attribution,
        fields.as_object().expect("notice fields"),
    )?;
    sent["thread_id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| error(review::Error::Store))
}

pub fn list(
    db: &Connection,
    context: &Context,
    grant: Option<&Grant>,
    after: Option<&str>,
) -> Result<Value, ErrorBody> {
    if let Some(after) = after {
        Uuid::parse_str(after).map_err(|_| ErrorBody::invalid_payload())?;
    }
    let actor = grant.map_or(
        Actor {
            channel: &context.channel_id,
            agent: &context.agent_id,
            device: "",
            label: "",
            visible_from: 1,
        },
        |grant| actor(context, grant),
    );
    let mut page = review::queue::page(db, &actor, after).map_err(error)?;
    if let Some(entries) = page["reviews"].as_array_mut() {
        for review in entries {
            let Some(id) = review["review_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
            else {
                continue;
            };
            let view = scoped_show(db, context, &actor, id, review["pass"].as_i64())?;
            review["status"] = view["status"].clone();
        }
    }
    Ok(page)
}

pub fn operator_show(db: &Connection, context: &Context, query: Query) -> Result<Value, ErrorBody> {
    let id = Uuid::parse_str(&query.review_id).map_err(|_| ErrorBody::invalid_payload())?;
    let actor = Actor {
        channel: &context.channel_id,
        agent: &context.agent_id,
        device: "",
        label: "",
        visible_from: 1,
    };
    scoped_show(db, context, &actor, id, query.pass)
}
