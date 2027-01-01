//! Local MCP adapters for approved agent operations.

use super::{result, transport_error};
use crate::{domain::ErrorBody, service};
use serde_json::{Map, Value, json};

#[derive(Clone, Copy)]
pub(super) enum AgentTool {
    Inbox,
    Send,
    Reply,
    Ack,
    Brief,
    Handoff,
    Decisions,
    Checklist,
    Lock,
    SyncCheck,
    Job,
    ApprovalRequest,
    Coordinator,
    Broker,
}

impl AgentTool {
    pub(super) const ALL: [Self; 14] = [
        Self::Inbox,
        Self::Send,
        Self::Reply,
        Self::Ack,
        Self::Brief,
        Self::Handoff,
        Self::Decisions,
        Self::Checklist,
        Self::Lock,
        Self::SyncCheck,
        Self::Job,
        Self::ApprovalRequest,
        Self::Coordinator,
        Self::Broker,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Inbox => "postquay_inbox",
            Self::Send => "postquay_send",
            Self::Reply => "postquay_reply",
            Self::Ack => "postquay_ack",
            Self::Brief => "postquay_brief",
            Self::Handoff => "postquay_handoff",
            Self::Decisions => "postquay_decisions",
            Self::Checklist => "postquay_checklist",
            Self::Lock => "postquay_lock",
            Self::SyncCheck => "postquay_sync_check",
            Self::Job => "postquay_job",
            Self::ApprovalRequest => "postquay_approval_request",
            Self::Coordinator => "postquay_coordinator",
            Self::Broker => "postquay_broker",
        }
    }

    pub(super) fn definition(self) -> Value {
        let (description, properties, required) = match self {
            Self::Inbox => (
                "Read the inbox for this approved channel.",
                json!({"open":{"type":"boolean"}, "limit":{"type":"integer","minimum":1},
                       "cursor":{"type":"string"}}),
                json!([]),
            ),
            Self::Send => (
                "Send a guarded message to the approved channel or a fleet topic.",
                json!({
                    "operation_id":{"type":"string","format":"uuid"},
                    "kind":{"type":"string","enum":["question","status"]},
                    "to":{"type":"string"}, "topic":{"type":"string"},
                    "subject":{"type":"string"}, "body":{"type":"string"},
                    "requires_response":{"type":"boolean"}, "allow_queue":{"type":"boolean"},
                    "blocking":{"type":"boolean"}, "priority":{"type":"string"},
                    "mentions":{"type":"array","items":{"type":"string"}},
                    "git_ref":{"type":"object"},
                    "attachments":{"type":"array","items":{"type":"string"}}
                }),
                json!(["operation_id", "kind", "body"]),
            ),
            Self::Reply => (
                "Send a guarded reply in a visible thread.",
                json!({
                    "operation_id":{"type":"string","format":"uuid"},
                    "parent_id":{"type":"string","format":"uuid"},
                    "kind":{"type":"string","enum":["ack","answer","clarification"]},
                    "subject":{"type":"string"}, "body":{"type":"string"},
                    "requires_response":{"type":"boolean"}, "allow_queue":{"type":"boolean"},
                    "lease_id":{"type":"string","format":"uuid"}, "fencing":{"type":"integer"},
                    "attachments":{"type":"array","items":{"type":"string"}}
                }),
                json!(["operation_id", "parent_id", "kind", "body"]),
            ),
            Self::Ack => (
                "Advance this role's channel or topic acknowledgement.",
                json!({"seq":{"type":"integer","minimum":0},"topic":{"type":"boolean"}}),
                json!(["seq"]),
            ),
            Self::Brief => (
                "Read the current role briefing.",
                json!({
                    "focus":{"type":"object","properties":{
                        "task_id":{"type":"string","format":"uuid"},
                        "review_id":{"type":"string","format":"uuid"}
                    },"additionalProperties":false}
                }),
                json!([]),
            ),
            Self::Handoff => (
                "Record a versioned handoff note for the current role.",
                json!({"note":{"type":"string","minLength":1,"maxLength":4096},
                       "operation_id":{"type":"string","format":"uuid"}}),
                json!(["note"]),
            ),
            Self::Decisions => (
                "List, pin or supersede a project or channel decision.",
                json!({
                    "action":{"type":"string","enum":["list","pin","supersede"]},
                    "scope":{"type":"string","enum":["project","channel"]},
                    "active":{"type":"boolean"},"after":{"type":"integer","minimum":0},
                    "decision":{"type":"string"}, "source_thread":{"type":"string","format":"uuid"},
                    "predecessor":{"type":"string","format":"uuid"},
                    "operation_id":{"type":"string","format":"uuid"}
                }),
                json!(["action"]),
            ),
            Self::Checklist => (
                "List, add or mark an executed project checklist action.",
                json!({
                    "action":{"type":"string","enum":["list","add","done"]},
                    "all":{"type":"boolean"},"after":{"type":"integer","minimum":0},
                    "title":{"type":"string"}, "merge_ref":{"type":"string"},
                    "item_id":{"type":"string","format":"uuid"}, "evidence":{"type":"string"},
                    "operation_id":{"type":"string","format":"uuid"}
                }),
                json!(["action"]),
            ),
            Self::Lock => (
                "Inspect, acquire or release a fenced project lock.",
                json!({"action":{"type":"string","enum":["list","acquire","release"]},
                       "key":{"type":"string"},"operation_id":{"type":"string","format":"uuid"}}),
                json!(["action"]),
            ),
            Self::SyncCheck => (
                "Replace the active role's touched paths and report overlaps in the repository.",
                json!({"repo":{"type":"string"},"branch":{"type":"string"},
                       "paths":{"type":"array","items":{"type":"string"}}}),
                json!(["repo", "branch", "paths"]),
            ),
            Self::Job => (
                "Start, update or finish the active role job.",
                json!({"action":{"type":"string","enum":["start","progress","finish"]},
                       "label":{"type":"string"},"stage":{"type":"string"},
                       "percent":{"type":"integer","minimum":0,"maximum":100}}),
                json!(["action", "label"]),
            ),
            Self::Broker => (
                "Read or route fleet role requests through the project coordinator.",
                json!({
                    "action":{"type":"string","enum":["inbox","ask","forward","answer","relay"]},
                    "broker_id":{"type":"string","format":"uuid"},
                    "operation_id":{"type":"string","format":"uuid"},
                    "coordinator_revision":{"type":"integer","minimum":1},
                    "role":{"type":"string"},
                    "body":{"type":"string"}
                }),
                json!(["action"]),
            ),
            Self::Coordinator => (
                "Read, acknowledge or reply to operator requests as the current coordinator.",
                json!({
                    "action":{"type":"string","enum":["inbox","ack","reply"]},
                    "conversation_request":{"type":"string","format":"uuid"},
                    "operation_id":{"type":"string","format":"uuid"},
                    "coordinator_revision":{"type":"integer","minimum":1},
                    "body":{"type":"string"}
                }),
                json!(["action"]),
            ),
            Self::ApprovalRequest => (
                "Request a scoped human decision for an action and artifact digest.",
                json!({"operation_id":{"type":"string","format":"uuid"},"action_class":{"type":"string"},
                       "target":{"type":"string"},"scope":{"type":"string"},"digest":{"type":"string"},
                       "reason":{"type":"string"}}),
                json!(["operation_id", "action_class", "target", "scope", "digest"]),
            ),
        };
        json!({
            "name": self.name(), "description": description,
            "inputSchema": {"type":"object", "properties": properties,
                            "required": required, "additionalProperties": false},
            "annotations": {"readOnlyHint": matches!(self, Self::Inbox | Self::Brief)},
        })
    }

    pub(super) fn call(self, session: &str, args: Map<String, Value>) -> Value {
        match self.dispatch(session, args) {
            Ok(Ok(mut envelope)) if envelope["ok"] == true => {
                result(envelope["data"].take(), false)
            }
            Ok(Ok(mut envelope)) => result(envelope["error"].take(), true),
            Ok(Err(error)) => transport_error(error),
            Err(error) => result(error.to_json(), true),
        }
    }

    fn dispatch(
        self,
        session: &str,
        mut args: Map<String, Value>,
    ) -> Result<Result<Value, service::ServiceError>, ErrorBody> {
        let schema = self.definition();
        let properties = schema["inputSchema"]["properties"]
            .as_object()
            .expect("tool properties");
        if args.iter().any(|(field, value)| {
            properties
                .get(field)
                .is_none_or(|property| !matches_type(value, property))
        }) || schema["inputSchema"]["required"]
            .as_array()
            .expect("tool required fields")
            .iter()
            .any(|key| !args.contains_key(key.as_str().expect("tool field name")))
        {
            return Err(ErrorBody::invalid_payload());
        }
        let result = match self {
            Self::Inbox => service::inbox(
                session,
                args.get("open").and_then(Value::as_bool).unwrap_or(false),
                args.get("limit")
                    .and_then(Value::as_u64)
                    .map(usize::try_from)
                    .transpose()
                    .map_err(|_| ErrorBody::invalid_payload())?,
                args.get("cursor").and_then(Value::as_str),
            ),
            Self::Send | Self::Reply => {
                let reply = matches!(self, Self::Reply);
                if !reply && crate::contract::is_topic_send(&args) {
                    let operation = crate::contract::topic_send(args)?;
                    return Ok(service::fleet_agent(session, operation));
                }
                crate::contract::reject_payload_fields(
                    if reply { "reply" } else { "send" },
                    &args,
                )?;
                args.insert("session".into(), json!(session));
                if reply {
                    service::reply(Value::Object(args))
                } else {
                    service::send(Value::Object(args))
                }
            }
            Self::Ack => {
                args.insert("kind".into(), json!("ack"));
                service::fleet_agent(session, Value::Object(args))
            }
            Self::Brief => {
                let focus = args.remove("focus");
                if !args.is_empty() {
                    return Err(ErrorBody::invalid_payload());
                }
                let mut operation = json!({"kind":"brief"});
                if let Some(focus) = focus {
                    operation["focus"] = focus;
                }
                service::fleet_agent(session, operation)
            }
            Self::Handoff => {
                args.entry("operation_id")
                    .or_insert_with(|| json!(uuid::Uuid::new_v4().to_string()));
                service::fleet_agent(session, json!({"kind":"handoff","input":args}))
            }
            Self::Decisions => {
                let scope = args.remove("scope");
                service::fleet_agent(
                    session,
                    json!({"kind":"decisions","scope":scope,"input":args}),
                )
            }
            Self::Checklist => {
                service::fleet_agent(session, json!({"kind":"checklist","input":args}))
            }
            Self::Lock => {
                let kind = match (
                    args.remove("action").as_ref().and_then(Value::as_str),
                    args.contains_key("key"),
                    args.contains_key("operation_id"),
                ) {
                    (Some("list"), false, false) => "lock_inspect",
                    (Some("acquire"), true, false) => "lock_acquire",
                    (Some("release"), true, true) => "lock_release",
                    _ => return Err(ErrorBody::invalid_payload()),
                };
                args.insert("kind".into(), json!(kind));
                service::fleet_agent(session, Value::Object(args))
            }
            Self::SyncCheck => {
                service::fleet_agent(session, json!({"kind":"sync_check","input":args}))
            }
            Self::Job => service::fleet_agent(session, json!({"kind":"job","job":args})),
            Self::Broker => {
                service::fleet_agent(session, json!({"kind":"project_broker","input":args}))
            }
            Self::Coordinator => service::fleet_agent(
                session,
                json!({"kind":"coordinator_conversation","input":args}),
            ),
            Self::ApprovalRequest => {
                service::fleet_agent(session, json!({"kind":"approval_request","input":args}))
            }
        };
        Ok(result)
    }
}

fn matches_type(value: &Value, property: &Value) -> bool {
    if let Some(options) = property["enum"].as_array()
        && !options.contains(value)
    {
        return false;
    }
    match property["type"].as_str() {
        Some("string") => value.as_str().is_some_and(|text| {
            property["minLength"]
                .as_u64()
                .is_none_or(|low| text.len() as u64 >= low)
                && property["maxLength"]
                    .as_u64()
                    .is_none_or(|high| text.len() as u64 <= high)
                && (property["format"] != "uuid" || crate::server::is_uuid(text))
        }),
        Some("integer") => value.as_i64().is_some_and(|n| {
            property["minimum"].as_i64().is_none_or(|low| n >= low)
                && property["maximum"].as_i64().is_none_or(|high| n <= high)
        }),
        Some("boolean") => value.is_boolean(),
        Some("object") => value.is_object(),
        Some("array") => value.as_array().is_some_and(|items| {
            items.len() <= 256
                && items
                    .iter()
                    .all(|item| matches_type(item, &property["items"]))
        }),
        _ => false,
    }
}
