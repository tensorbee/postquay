//! Versioned command envelope shared by the CLI and the local service.
//!
//! The documented shape is one object with `version`, `ok`, `request_id`,
//! `context` and either `data` or a structured `error`. Request IDs are UUIDs
//! generated once per invocation. The foreground service implements local
//! context, send, reply, inbox, thread and receipt; other agent operations
//! fail closed through this module.

use serde_json::{Value, json};
use uuid::Uuid;

pub const PROTOCOL_VERSION: u64 = 1;

/// Agent operations named by the portable command surface. Routing recognises
/// them so an unavailable service is distinct from an unsupported operation.
pub const AGENT_OPERATIONS: &[&str] = &[
    "context",
    "inbox",
    "thread",
    "attachment",
    "claim",
    "renew",
    "release",
    "send",
    "reply",
    "resolve",
    "receipt",
    "wait",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorBody {
    pub code: &'static str,
    pub retryable: bool,
    pub description: String,
}

impl ErrorBody {
    pub fn new(code: &'static str, retryable: bool, description: impl Into<String>) -> Self {
        Self {
            code,
            retryable,
            description: description.into(),
        }
    }

    pub fn missing_command() -> Self {
        Self::new(
            "missing_command",
            false,
            "No command was given. Run postquay --help for supported commands.",
        )
    }

    pub fn unsupported() -> Self {
        Self::new(
            "unsupported_command",
            false,
            "Unsupported command. Run postquay --help for supported commands.",
        )
    }

    pub fn json_required() -> Self {
        Self::new("json_required", false, "Agent operation requires --json.")
    }

    pub fn service_unavailable() -> Self {
        Self::new(
            "service_unavailable",
            true,
            "Agent commands are not implemented yet.",
        )
    }

    pub fn stdin_required() -> Self {
        Self::new(
            "stdin_required",
            false,
            "send and reply require JSON on stdin through --stdin.",
        )
    }

    pub fn invalid_payload() -> Self {
        Self::new(
            "invalid_payload",
            false,
            "The message payload is invalid or contains unsupported fields.",
        )
    }

    pub fn input_too_large() -> Self {
        Self::new(
            "input_too_large",
            false,
            "The stdin payload exceeds the local input limit.",
        )
    }

    pub fn reserved_field() -> Self {
        Self::new(
            "reserved_field",
            false,
            "The stdin payload contains a reserved protocol field.",
        )
    }

    /// Suggested process status from the documented exit codes.
    pub fn exit_code(&self) -> u8 {
        match self.code {
            "service_unavailable" | "channel_stopped" | "binding_disabled" | "service_paused" => 4,
            "missing_context" | "ambiguous_binding" => 3,
            "stale_generation" => 6,
            _ => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Envelope {
    pub request_id: String,
    pub context: Value,
    pub data: Option<Value>,
    pub error: Option<ErrorBody>,
}

impl Envelope {
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn success(request_id: String, context: Value, data: Value) -> Self {
        Self {
            request_id,
            context,
            data: Some(data),
            error: None,
        }
    }

    pub fn failure(request_id: String, error: ErrorBody) -> Self {
        Self {
            request_id,
            context: Value::Null,
            data: None,
            error: Some(error),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("version".into(), json!(PROTOCOL_VERSION));
        object.insert("ok".into(), Value::Bool(self.error.is_none()));
        object.insert("request_id".into(), Value::String(self.request_id.clone()));
        object.insert("context".into(), self.context.clone());
        match (&self.data, &self.error) {
            (Some(data), None) => {
                object.insert("data".into(), data.clone());
            }
            (_, Some(error)) => {
                object.insert(
                    "error".into(),
                    json!({
                        "code": error.code,
                        "retryable": error.retryable,
                        "description": error.description,
                    }),
                );
            }
            _ => {}
        }
        Value::Object(object)
    }
}

impl std::fmt::Display for Envelope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.to_json())
    }
}

pub fn request_id() -> String {
    Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_envelope_matches_the_documented_shape() {
        let id = request_id();
        Uuid::parse_str(&id).expect("request ID is a UUID");
        let envelope = Envelope::failure(id.clone(), ErrorBody::unsupported());
        let value = envelope.to_json();

        assert_eq!(value["version"].as_u64(), Some(PROTOCOL_VERSION));
        assert_eq!(value["ok"].as_bool(), Some(false));
        assert_eq!(value["request_id"].as_str(), Some(id.as_str()));
        assert_eq!(value["context"], Value::Null);
        assert_eq!(value["error"]["code"].as_str(), Some("unsupported_command"));
        assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
        assert!(value.get("data").is_none());
    }

    #[test]
    fn success_envelope_carries_context_and_data_without_error() {
        let envelope = Envelope::success(
            request_id(),
            json!({"service": "local"}),
            json!({"threads": 0}),
        );
        let value = envelope.to_json();

        assert_eq!(value["version"].as_u64(), Some(PROTOCOL_VERSION));
        assert_eq!(value["ok"].as_bool(), Some(true));
        assert_eq!(value["context"]["service"].as_str(), Some("local"));
        assert_eq!(value["data"]["threads"].as_u64(), Some(0));
        assert!(value.get("error").is_none());
    }
}
