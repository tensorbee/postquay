//! Read-only briefing selection across authorised task and review journals.
use crate::{
    domain::ErrorBody,
    review::{self, Actor},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(crate) const LIMIT: usize = 16;
const MAX_BYTES: usize = 24 * 1024;
const TEXT_BYTES: usize = 1536;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Focus {
    pub task_id: Option<String>,
    pub review_id: Option<String>,
    #[serde(default)]
    pub view: View,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct View {
    #[serde(default)]
    pub preview: bool,
    pub revision: Option<String>,
    #[serde(default)]
    pub explain_omissions: bool,
}

impl View {
    pub fn tool_schema() -> Value {
        json!({"type":"object","properties":{
            "preview":{"type":"boolean"},
            "revision":{"type":"string","pattern":"^[0-9a-fA-F]{64}$"},
            "explain_omissions":{"type":"boolean"}
        },"additionalProperties":false})
    }

    pub fn requested(&self) -> bool {
        self.preview || self.revision.is_some() || self.explain_omissions
    }
}

impl Focus {
    pub fn validate(&self) -> bool {
        self.task_id
            .iter()
            .chain(&self.review_id)
            .all(|id| crate::server::is_uuid(id))
            && self.view.revision.as_ref().is_none_or(|revision| {
                revision.len() == 64 && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
    }
}

pub(crate) struct Selection {
    packet: Value,
    view: View,
    omissions: Vec<Value>,
}

impl Selection {
    pub(crate) fn new(focus: &Focus, checkout: Value, source: Value) -> Self {
        Self {
            packet: json!({
                "focus": {"task_id":focus.task_id, "review_id":focus.review_id},
                "checkout": checkout, "source": source,
                "items": [], "continue_with": [],
            }),
            view: focus.view.clone(),
            omissions: Vec::new(),
        }
    }

    pub(crate) fn overflow(&mut self, read: &str) {
        let list = self.packet["continue_with"].as_array_mut().expect("array");
        if !list.iter().any(|value| value == read) {
            list.push(json!(read));
        }
    }

    fn omit(&mut self, id: &Value, kind: &Value, reason: &str) {
        if self.view.explain_omissions && self.omissions.len() < LIMIT {
            self.omissions
                .push(json!({"source_id":id,"kind":kind,"reason":reason}));
        }
    }

    pub(crate) fn add(&mut self, mut item: Value, continuation: &str) {
        if let Some(text) = item["text"].as_str()
            && text.len() > TEXT_BYTES
        {
            let boundary = text.floor_char_boundary(TEXT_BYTES);
            item["text"] = json!(&text[..boundary]);
            item["text_truncated"] = json!(true);
            self.overflow(continuation);
        }
        let used = self.packet.to_string().len();
        let item_size = item.to_string().len();
        let rows = self.packet["items"].as_array_mut().expect("array");
        if rows.len() == LIMIT || used + item_size + 1024 > MAX_BYTES {
            self.overflow(continuation);
            self.omit(&item["source_id"], &item["kind"], "packet_limit");
        } else {
            rows.push(item);
        }
    }

    pub(crate) fn add_task_events(&mut self, events: Vec<Value>, continuation: &str) {
        if events.len() > LIMIT {
            self.overflow(continuation);
        }
        for event in events.into_iter().take(LIMIT) {
            let kind = event["kind"].as_str().unwrap_or_default();
            let (reason, evidence) = match kind {
                "blocker" => ("task_blocker_report", "reported"),
                "decision" => ("task_decision_note", "reported"),
                "check" => ("check_for_task", "unverified"),
                _ => ("task_progress", "reported"),
            };
            let mut item = json!({
                "kind": kind, "reason": reason, "evidence": evidence,
                "source_id": event["event_id"], "sequence": event["sequence"],
                "text": event["text"], "base_commit": event["base_commit"],
                "checkout_dirty": event["checkout_dirty"], "binding_id": event["binding_id"],
            });
            if event["references"]
                .as_array()
                .is_some_and(|paths| !paths.is_empty())
            {
                item["references"] = event["references"].clone();
            }
            self.add(item, continuation);
        }
    }

    pub(crate) fn add_reviews(&mut self, reviews: Vec<Value>, continuation: &str) {
        for review in reviews {
            let target = &review["target"];
            let review_id = &review["review_id"];
            let required = json!({
                "kind":"review", "reason":"active_review_pass", "source_id": review_id,
                "pass": review["pass"], "target":target, "status":review["status"],
                "evidence":"review_record",
            });
            self.add(required, continuation);
            for finding in review["findings"].as_array().into_iter().flatten() {
                if !matches!(
                    finding["state"].as_str(),
                    Some("open" | "awaiting_verification")
                ) {
                    self.omit(
                        &finding["finding_id"],
                        &json!("finding"),
                        "finding_resolved",
                    );
                    continue;
                }
                let details = &finding["details"];
                self.add(
                    json!({
                        "kind":"finding", "reason":"unresolved_review_finding",
                        "source_id":finding["finding_id"], "review_id":review_id,
                        "pass":review["pass"], "state":finding["state"], "text":details["summary"],
                        "target":target, "evidence":"review_record",
                    }),
                    continuation,
                );
            }
        }
    }

    pub(crate) fn finish(mut self) -> Value {
        refresh_revision(&mut self.packet);
        let mut result = json!({"focused_briefing":self.packet});
        if self.view.preview {
            result["preview"] = json!(true);
        }
        if self.view.explain_omissions {
            result["omissions"] = json!(self.omissions);
        }
        if let Some(expected) = self.view.revision {
            result["expected_revision"] = json!(expected);
            update_revision_match(&mut result);
        }
        result
    }
}

pub(crate) fn update_revision_match(data: &mut Value) {
    if let Some(expected) = data.get("expected_revision").and_then(Value::as_str) {
        let matches = data["focused_briefing"]["context_revision"]
            .as_str()
            .is_some_and(|revision| revision.eq_ignore_ascii_case(expected));
        data["revision_matches"] = json!(matches);
    }
}

fn refresh_revision(packet: &mut Value) {
    packet
        .as_object_mut()
        .expect("brief packet")
        .remove("context_revision");
    packet["context_revision"] = json!(format!("{:x}", Sha256::digest(packet.to_string())));
}

/// Annotate claims only when the currently observed checkout can establish a relation.
pub(crate) fn observe(
    packet: &mut Value,
    checkout: Value,
    binding: Option<&str>,
    root: Option<&std::path::Path>,
) {
    let canonical = root.and_then(|path| path.canonicalize().ok());
    for item in packet["items"].as_array_mut().into_iter().flatten() {
        let references = item
            .as_object_mut()
            .and_then(|fields| fields.remove("references"));
        if let Some(references) = references
            && binding.is_some()
            && item["binding_id"].as_str() == binding
        {
            let missing =
                crate::task_checkout::unavailable_references(&references, canonical.as_deref());
            if !missing.is_empty() {
                item["unavailable_references"] = json!(missing);
            }
        }
        if matches!(item["kind"].as_str(), Some("check" | "review" | "finding")) {
            let claimed = if item["kind"] == "check" {
                item["base_commit"].as_str()
            } else {
                item["target"]["revision"]["head"].as_str()
            };
            let same_worktree = item["kind"] != "check"
                || binding.is_none()
                || item["binding_id"]
                    .as_str()
                    .is_none_or(|own| Some(own) == binding);
            item["applicability"] = json!(match (claimed, checkout["head"].as_str()) {
                (Some(left), Some(right)) if !left.eq_ignore_ascii_case(right) => "stale",
                _ if !same_worktree => "other_worktree",
                (Some(_), Some(_))
                    if item["checkout_dirty"] == true
                        || checkout["dirty"] == true
                        || item.get("unavailable_references").is_some() =>
                    "unverified",
                (Some(_), Some(_)) => "matches_revision",
                _ => "unverified",
            });
        }
    }
    packet["checkout"] = checkout;
    refresh_revision(packet);
}

pub(crate) fn authorised_reviews(
    db: &Connection,
    actor: &Actor<'_>,
    focus: &Focus,
    server: bool,
) -> Result<(Vec<Value>, bool), review::Error> {
    let unavailable = if server {
        "SELECT 1 FROM message_retirements m
         WHERE m.channel_id = p.channel_id AND m.message_id = p.thread_id"
    } else {
        "SELECT 1 FROM messages m
         WHERE m.channel_id = p.channel_id AND m.message_id = p.thread_id AND m.evicted_at IS NOT NULL"
    };
    let mut query = db.prepare_cached(&format!(
        "SELECT t.review_id FROM review_threads t
         WHERE t.channel_id = ?1 AND (t.requester_id = ?2 OR t.reviewer_id = ?2)
           AND t.visibility_seq >= ?3 AND (?4 IS NULL OR t.task_id = ?4)
           AND (?5 IS NULL OR t.review_id = ?5)
           AND NOT EXISTS (
             SELECT 1 FROM review_passes p
             WHERE p.channel_id = t.channel_id AND p.review_id = t.review_id AND p.pass = t.active_pass
               AND EXISTS ({unavailable})
           )
         ORDER BY t.updated_at DESC, t.review_id LIMIT ?6"
    ))?;
    let ids = query
        .query_map(
            params![
                actor.channel,
                actor.agent,
                actor.visible_from,
                focus.task_id,
                focus.review_id,
                LIMIT as i64 + 1
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if focus.review_id.is_some() && ids.is_empty() {
        return Err(review::Error::Unavailable);
    }
    let more = ids.len() > LIMIT;
    let mut views = Vec::new();
    for id in ids.into_iter().take(LIMIT) {
        views.push(review::show(
            db,
            actor,
            Uuid::parse_str(&id).map_err(|_| review::Error::Store)?,
            None,
        )?);
    }
    Ok((views, more))
}

pub(crate) fn local(
    db: &Connection,
    channel: &str,
    agent: &str,
    focus: &Focus,
    include_reviews: bool,
) -> Result<Value, ErrorBody> {
    if !focus.validate() || focus.task_id.is_none() {
        return Err(ErrorBody::invalid_payload());
    }
    let storage = |_| crate::bindings::journal_error();
    let tx = db.unchecked_transaction().map_err(storage)?;
    let task = focus.task_id.as_deref().expect("task focus");
    let (title, goal, revision): (String, String, i64) = tx
        .query_row(
            "SELECT title, goal, brief_revision FROM tasks WHERE channel_id = ?1 AND task_id = ?2",
            params![channel, task],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(storage)?
        .ok_or_else(|| ErrorBody::new("not_found", false, "That task is unavailable."))?;
    let publication = crate::task_publication::state(&tx, channel, task)?;
    let sync_state = publication
        .as_ref()
        .and_then(|value| value["state"].as_str())
        .unwrap_or("local_only");
    let latest: Option<i64> = tx
        .query_row(
            "SELECT max(sequence) FROM task_events WHERE channel_id = ?1 AND task_id = ?2",
            params![channel, task],
            |row| row.get(0),
        )
        .map_err(storage)?;
    let mut selected = Selection::new(
        focus,
        Value::Null,
        json!({"task_revision": revision, "scope":"local", "sync_state":sync_state, "task_sequence": latest}),
    );
    selected.add(json!({
        "kind":"goal", "reason":"selected_task_goal", "source_id":task, "title":title, "text":goal,
    }), "task_resume");
    let actor = Actor {
        channel,
        agent,
        visible_from: 1,
        device: "",
        label: "",
    };
    let (reviews, more) = if include_reviews {
        authorised_reviews(&tx, &actor, focus, false).map_err(crate::review_local::error)?
    } else if focus.review_id.is_some() {
        return Err(crate::review_local::error(review::Error::Unavailable));
    } else {
        (Vec::new(), false)
    };
    let mut query = tx.prepare_cached(
        "SELECT event_id, sequence, kind, body, base_commit, checkout_dirty, binding_id, path_references
         FROM task_events WHERE channel_id = ?1 AND task_id = ?2 AND kind IN ('blocker', 'decision', 'check', 'progress')
         ORDER BY CASE kind WHEN 'blocker' THEN 0 WHEN 'decision' THEN 1 WHEN 'check' THEN 2 ELSE 3 END,
                  sequence DESC LIMIT ?3",
    ).map_err(storage)?;
    let events = query.query_map(params![channel, task, LIMIT as i64 + 1], |row| {
        let paths: String = row.get(7)?;
        let references: Vec<String> = serde_json::from_str(&paths).map_err(|cause| {
            rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(cause))
        })?;
        Ok(json!({
            "event_id":row.get::<_, String>(0)?, "sequence":row.get::<_, i64>(1)?,
            "kind":row.get::<_, String>(2)?, "text":row.get::<_, String>(3)?,
            "base_commit":row.get::<_, Option<String>>(4)?, "checkout_dirty":row.get::<_, Option<bool>>(5)?,
            "binding_id":row.get::<_, String>(6)?, "references":references,
        }))
    }).map_err(storage)?.collect::<rusqlite::Result<Vec<_>>>().map_err(storage)?;
    let (priority, supplement): (Vec<_>, Vec<_>) = events
        .into_iter()
        .partition(|item| item["kind"] != "progress");
    selected.add_task_events(priority, "task_resume");
    selected.add_reviews(reviews, "review_list");
    if more {
        selected.overflow("review_list");
    }
    selected.add_task_events(supplement, "task_resume");
    Ok(selected.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_bound_applies_to_escaped_text_and_keeps_the_required_continuation() {
        let focus = Focus::default();
        let mut selection = Selection::new(&focus, Value::Null, Value::Null);
        for id in 0..32 {
            selection.add(
                json!({
                    "kind":"blocker", "source_id":id, "text":"é\u{0000}".repeat(1600),
                }),
                "task_resume",
            );
        }
        let packet = &selection.finish()["focused_briefing"];
        let rows = packet["items"].as_array().unwrap();
        assert_eq!(rows[0]["text_truncated"], true);
        assert!(rows.len() < LIMIT);
        assert!(packet.to_string().len() < MAX_BYTES);
        assert_eq!(packet["continue_with"], json!(["task_resume"]));
    }
}
