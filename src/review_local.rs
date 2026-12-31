//! Local review operations in the daemon's approved binding.
use crate::{
    bindings::Context,
    domain::ErrorBody,
    messages::{self, MessageAttribution},
    review::{
        self, Actor, ResolvedRequest,
        mutations::{Action, Mutation, Observation},
    },
    review_target::Target,
    session::Grant,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{Instant, SystemTime},
};
use uuid::Uuid;

pub struct Write {
    pub receipt: Value,
    pub notice: Option<Value>,
}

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
        review::Error::PassFull => ErrorBody::new(
            "review_pass_full",
            false,
            crate::domain::REVIEW_PASS_FULL_DESCRIPTION,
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

pub enum WriteAction {
    Request(review::Request),
    Mutate(Mutation),
}

pub enum PreparedWrite {
    Replay(Write),
    Ready(WriteAction),
    Observe(WriteCheck),
}

pub struct WriteCheck {
    action: WriteAction,
    evidence: WriteEvidence,
}

enum WriteEvidence {
    Existing {
        target: Value,
        origin: Option<Origin>,
    },
    WorkingTree(Target),
}

pub struct CheckedWrite {
    pub action: WriteAction,
    pub fingerprint: Option<String>,
    pub available: bool,
}

impl WriteCheck {
    pub fn observe(self, root: &Path, deadline: Instant) -> (CheckedWrite, Vec<Origin>) {
        let (fingerprint, available, origins) = match self.evidence {
            WriteEvidence::Existing { target, origin } => {
                let available = target_availability(
                    &target,
                    root,
                    origin.as_ref().map(|origin| Path::new(&origin.root)),
                    deadline,
                ) == "available";
                (None, available, origin.into_iter().collect())
            }
            WriteEvidence::WorkingTree(target) => {
                (target.fingerprint_before(root, deadline), false, Vec::new())
            }
        };
        (
            CheckedWrite {
                action: self.action,
                fingerprint,
                available,
            },
            origins,
        )
    }
}

impl WriteAction {
    pub fn prepare(
        self,
        db: &Connection,
        context: &Context,
        grant: &Grant,
    ) -> Result<PreparedWrite, ErrorBody> {
        let actor = actor(context, grant);
        let evidence = match &self {
            Self::Request(input) => {
                if context.remote_channel_id.is_some() || !input.target.valid(false) {
                    return Err(ErrorBody::invalid_payload());
                }
                if let Some(receipt) = review::replay_request(db, &actor, input).map_err(error)?
                    && receipt["thread_id"].is_string()
                {
                    return Ok(PreparedWrite::Replay(Write {
                        receipt,
                        notice: None,
                    }));
                }
                input
                    .target
                    .working_tree
                    .as_ref()
                    .map(|_| WriteEvidence::WorkingTree(input.target.clone()))
            }
            Self::Mutate(input) => {
                if let Some(receipt) =
                    review::mutations::replay_mutation(db, &actor, input).map_err(error)?
                    && (!matches!(input.action, Action::Rerequest { .. })
                        || receipt["thread_id"].is_string())
                {
                    return Ok(PreparedWrite::Replay(Write {
                        receipt,
                        notice: None,
                    }));
                }
                let id =
                    Uuid::parse_str(&input.review_id).map_err(|_| ErrorBody::invalid_payload())?;
                let view = review::pass_header(db, &actor, id, Some(input.pass)).map_err(error)?;
                let pass =
                    Uuid::parse_str(&input.pass_id).map_err(|_| ErrorBody::invalid_payload())?;
                if view["pass_id"] != pass.to_string() {
                    return Err(error(review::Error::StalePass));
                }
                match &input.action {
                    Action::Assess { .. } | Action::Verdict { .. } | Action::Block { .. } => {
                        if view["reviewer_id"] != actor.agent {
                            return Err(unavailable());
                        }
                        Some(WriteEvidence::Existing {
                            origin: review_origin(db, context, &view)?,
                            target: view["target"].clone(),
                        })
                    }
                    Action::Rerequest { target, .. } if target.working_tree.is_some() => {
                        if view["requester_id"] != actor.agent {
                            return Err(unavailable());
                        }
                        Some(WriteEvidence::WorkingTree(target.clone()))
                    }
                    _ => None,
                }
            }
        };
        Ok(match evidence {
            Some(evidence) => PreparedWrite::Observe(WriteCheck {
                action: self,
                evidence,
            }),
            None => PreparedWrite::Ready(self),
        })
    }
}

impl CheckedWrite {
    pub fn commit(
        self,
        db: &mut Connection,
        context: &Context,
        grant: &Grant,
    ) -> Result<Write, ErrorBody> {
        let fingerprint = self.fingerprint.as_deref();
        match self.action {
            WriteAction::Request(input) => request(db, context, grant, input, fingerprint),
            WriteAction::Mutate(input) => {
                mutate(db, context, grant, input, fingerprint, self.available)
            }
        }
    }
}

fn request(
    db: &mut Connection,
    context: &Context,
    grant: &Grant,
    input: review::Request,
    fingerprint: Option<&str>,
) -> Result<Write, ErrorBody> {
    if context.remote_channel_id.is_some() || !input.target.valid(false) {
        return Err(ErrorBody::invalid_payload());
    }
    let actor = actor(context, grant);
    let now = crate::server::events::rfc3339_utc(SystemTime::now());
    let tx = db.transaction().map_err(storage)?;
    if let Some(receipt) = review::replay_request(&tx, &actor, &input).map_err(error)?
        && receipt["thread_id"].is_string()
    {
        return Ok(Write {
            receipt,
            notice: None,
        });
    }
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
        fingerprint,
    };
    let mut receipt = review::request(&tx, &actor, &input, &resolved).map_err(error)?;
    let review_id = receipt["review_id"].as_str().expect("local review receipt");
    let fields = json!({
        "kind": "question",
        "operation_id": review_id,
        "to": input.reviewer,
        "subject": format!("Review requested {review_id}"),
        "body": format!("Review {review_id}, pass 1. Use postquay agent review show --id {review_id} --json."),
    });
    let sent = messages::send_in_transaction(
        &tx,
        context,
        &attribution(grant),
        fields.as_object().expect("notice fields"),
    )?;
    let thread = sent["thread_id"]
        .as_str()
        .or_else(|| sent["message_id"].as_str())
        .ok_or_else(|| error(review::Error::Store))?;
    review::record_notice(&tx, &actor, &mut receipt, thread).map_err(error)?;
    tx.commit().map_err(storage)?;
    Ok(Write {
        receipt,
        notice: Some(sent),
    })
}

/// Keep Git inspection out of the daemon when the caller reads a shared pass.
pub fn annotate_shared_response(mut response: Value) -> Value {
    if response["ok"] == true
        && response["context"]["remote_channel_id"].is_string()
        && response["data"]["target_state"] == "unverified"
        && let Some(root) = response["context"]["root"].as_str()
    {
        let data = &response["data"];
        let availability = target_state(data, Path::new(root), None);
        response["data"]["target_state"] = json!(availability);
        if availability != "available" && response["data"]["verdict"].is_null() {
            response["data"]["status"] = json!("blocked");
        }
    }
    response
}

pub fn target_state(view: &Value, checkout: &Path, origin_root: Option<&Path>) -> &'static str {
    target_availability(
        &view["target"],
        checkout,
        origin_root,
        Instant::now() + std::time::Duration::from_secs(8),
    )
}

fn target_availability(
    target_data: &Value,
    checkout: &Path,
    origin_root: Option<&Path>,
    deadline: Instant,
) -> &'static str {
    let Ok(target) =
        serde_json::from_value::<crate::review_target::Target>(target_data["revision"].clone())
    else {
        return "target_unavailable";
    };
    if target.working_tree.is_none() {
        return if target.commits_available_before(checkout, deadline) {
            "available"
        } else if Instant::now() >= deadline {
            "unverified"
        } else {
            "target_unavailable"
        };
    }
    let Some(origin_root) = origin_root else {
        return "target_unavailable";
    };
    if !target.commits_available_before(origin_root, deadline) {
        return if Instant::now() >= deadline {
            "unverified"
        } else {
            "target_unavailable"
        };
    }
    if target_data["fingerprint"].as_str().is_some_and(|saved| {
        target.fingerprint_before(origin_root, deadline).as_deref() == Some(saved)
    }) {
        "available"
    } else if Instant::now() >= deadline {
        "unverified"
    } else {
        "target_stale"
    }
}

pub fn show(
    db: &Connection,
    context: &Context,
    grant: &Grant,
    query: Query,
) -> Result<Read, ErrorBody> {
    let id = Uuid::parse_str(&query.review_id).map_err(|_| ErrorBody::invalid_payload())?;
    scoped_show(db, context, &actor(context, grant), id, query.pass)
}

fn scoped_show(
    db: &Connection,
    context: &Context,
    actor: &Actor<'_>,
    id: Uuid,
    pass: Option<i64>,
) -> Result<Read, ErrorBody> {
    let mut view = review::show(db, actor, id, pass).map_err(error)?;
    let origin = review_origin(db, context, &view)?;
    let check = TargetRead {
        row: None,
        target: view["target"].clone(),
        origin,
    };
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
    Ok(Read {
        data: view,
        checks: vec![check],
    })
}

#[derive(PartialEq, Eq)]
pub struct Origin {
    binding: String,
    root: String,
}

impl Origin {
    pub fn still_current(&self, db: &Connection, channel: &str) -> Result<bool, ErrorBody> {
        Ok(origin_root(db, channel, &self.binding)?.as_deref() == Some(&self.root))
    }
}

fn origin_root(db: &Connection, channel: &str, binding: &str) -> Result<Option<String>, ErrorBody> {
    db.query_row(
        "SELECT canonical_root FROM bindings WHERE channel_id = ?1 AND binding_id = ?2 AND enabled = 1",
        params![channel, binding],
        |row| row.get(0),
    )
    .optional()
    .map_err(storage)
}

fn review_origin(
    db: &Connection,
    context: &Context,
    view: &Value,
) -> Result<Option<Origin>, ErrorBody> {
    let Some(binding) = view["target"]["origin_binding"].as_str() else {
        return Ok(None);
    };
    Ok(
        origin_root(db, &context.channel_id, binding)?.map(|root| Origin {
            binding: binding.to_owned(),
            root,
        }),
    )
}

struct TargetRead {
    row: Option<usize>,
    target: Value,
    origin: Option<Origin>,
}

pub struct Read {
    data: Value,
    checks: Vec<TargetRead>,
}

impl Read {
    pub fn into_unchanged(self) -> Result<Value, Self> {
        if self.checks.is_empty() {
            Ok(self.data)
        } else {
            Err(self)
        }
    }

    pub fn observe(mut self, root: &Path, deadline: Instant) -> (Value, Vec<Origin>) {
        let mut origins = Vec::new();
        for check in self.checks {
            let availability = if Instant::now() >= deadline {
                "unverified"
            } else {
                target_availability(
                    &check.target,
                    root,
                    check.origin.as_ref().map(|origin| Path::new(&origin.root)),
                    deadline,
                )
            };
            if let Some(origin) = check.origin
                && !origins.contains(&origin)
            {
                origins.push(origin);
            }
            let view = if let Some(index) = check.row {
                &mut self.data["reviews"][index]
            } else {
                &mut self.data
            };
            view["target_state"] = json!(availability);
            if matches!(availability, "target_unavailable" | "target_stale")
                && view["verdict"].is_null()
            {
                view["status"] = json!("blocked");
            }
        }
        (self.data, origins)
    }
}

fn mutate(
    db: &mut Connection,
    context: &Context,
    grant: &Grant,
    input: Mutation,
    fingerprint: Option<&str>,
    available: bool,
) -> Result<Write, ErrorBody> {
    let actor = actor(context, grant);
    if let Some(receipt) = review::mutations::replay_mutation(db, &actor, &input).map_err(error)?
        && (!matches!(input.action, Action::Rerequest { .. }) || receipt["thread_id"].is_string())
    {
        return Ok(Write {
            receipt,
            notice: None,
        });
    }
    let id = Uuid::parse_str(&input.review_id).map_err(|_| ErrorBody::invalid_payload())?;
    let view = review::pass_header(db, &actor, id, Some(input.pass)).map_err(error)?;
    let observation = Observation {
        now: &crate::server::events::rfc3339_utc(SystemTime::now()),
        origin_binding: Some(&context.binding),
        fingerprint,
        available,
    };
    let tx = db.transaction().map_err(storage)?;
    let mut receipt =
        review::mutations::mutate(&tx, &actor, &input, &observation).map_err(error)?;
    let notice =
        if matches!(input.action, Action::Rerequest { .. }) && receipt["thread_id"].is_null() {
            let notice = receipt["notice_id"]
                .as_str()
                .ok_or_else(|| error(review::Error::Store))?;
            let pass = receipt["pass"]
                .as_i64()
                .ok_or_else(|| error(review::Error::Store))?;
            let sent = rereview_notice(&tx, context, grant, &view, id, pass, notice)?;
            let thread = sent["thread_id"]
                .as_str()
                .or_else(|| view["thread_id"].as_str())
                .or_else(|| sent["message_id"].as_str())
                .ok_or_else(|| error(review::Error::Store))?;
            review::record_notice(&tx, &actor, &mut receipt, thread).map_err(error)?;
            Some(sent)
        } else {
            None
        };
    tx.commit().map_err(storage)?;
    Ok(Write { receipt, notice })
}

fn rereview_notice(
    db: &rusqlite::Transaction<'_>,
    context: &Context,
    grant: &Grant,
    view: &Value,
    id: Uuid,
    pass: i64,
    notice: &str,
) -> Result<Value, ErrorBody> {
    match messages::receipt(db, context, notice) {
        Ok(mut receipt) => {
            receipt["replayed"] = json!(true);
            return Ok(receipt);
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
        match messages::reply_in_transaction(
            db,
            context,
            &attribution,
            fields.as_object().expect("notice fields"),
        ) {
            Ok(sent) => return Ok(sent),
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
    messages::send_in_transaction(
        db,
        context,
        &attribution,
        fields.as_object().expect("notice fields"),
    )
}

pub fn list(
    db: &Connection,
    context: &Context,
    grant: Option<&Grant>,
    after: Option<&str>,
) -> Result<Read, ErrorBody> {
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
    let page = review::queue::page(db, &actor, after).map_err(error)?;
    let mut checks = Vec::new();
    if let Some(entries) = page["reviews"].as_array() {
        for (index, entry) in entries.iter().enumerate() {
            if !matches!(
                entry["status"].as_str(),
                Some("review_requested" | "awaiting_re_review")
            ) {
                continue;
            }
            let id = entry["review_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or_else(|| error(review::Error::Store))?;
            let pass = entry["pass"].as_i64();
            let header = review::pass_header(db, &actor, id, pass).map_err(error)?;
            checks.push(TargetRead {
                row: Some(index),
                origin: review_origin(db, context, &header)?,
                target: header["target"].clone(),
            });
        }
    }
    Ok(Read { data: page, checks })
}

pub fn operator_show(db: &Connection, context: &Context, query: Query) -> Result<Read, ErrorBody> {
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
