//! Local MCP transport for approved workspace operations.
mod agent_tools;
use crate::service;
use serde_json::{Value, json};
use std::io::{self, BufRead, Read, Write};

const VERSION: &str = "2025-11-25";
const MAX_LINE: u64 = crate::ipc::REQUEST_LIMIT as u64;

#[derive(Clone, Copy)]
enum Tool {
    Resume,
    Append,
    Shared,
    SharedAppend,
}

impl Tool {
    const ALL: [Self; 4] = [Self::Resume, Self::Append, Self::Shared, Self::SharedAppend];

    fn name(self) -> &'static str {
        match self {
            Self::Resume => "postquay_memory_resume",
            Self::Append => "postquay_memory_append",
            Self::Shared => "postquay_memory_shared",
            Self::SharedAppend => "postquay_memory_shared_append",
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Resume => "memory_resume",
            Self::Append => "memory_append",
            Self::Shared => "memory_shared",
            Self::SharedAppend => "memory_shared_append",
        }
    }

    fn definition(self) -> Value {
        let (description, properties, required) = match self {
            Self::Resume => (
                "Read a saved task from your approved workspace.",
                json!({"task_id": {"type": "string", "format": "uuid"},
                    "before": {"type": "integer", "minimum": 1},
                    "focused": {"type": "boolean"},
                    "review_id": {"type": "string", "format": "uuid"},
                    "view": crate::focused_briefing::View::tool_schema()}),
                json!(["task_id"]),
            ),
            Self::Shared => (
                "Read a shared task from your approved channel.",
                json!({"task_id": {"type": "string", "format": "uuid"},
                    "after": {"type": "integer", "minimum": 0, "default": 0}}),
                json!(["task_id"]),
            ),
            Self::Append | Self::SharedAppend => {
                let mut properties = json!({
                    "task_id": {"type": "string", "format": "uuid"},
                    "operation_id": {"type": "string", "format": "uuid"},
                    "kind": {"type": "string", "enum": ["decision", "progress", "blocker", "check"]},
                    "text": {"type": "string", "minLength": 1, "maxLength": 8192},
                    "references": {"type": "array", "maxItems": 16, "items": {"type": "string"}},
                });
                let description = if matches!(self, Self::SharedAppend) {
                    properties["kind"]["enum"] =
                        json!(["decision", "progress", "blocker", "check", "brief"]);
                    properties["commit"] = json!({"type": "string"});
                    properties["dirty"] = json!({"type": "boolean"});
                    properties["title"] = json!({"type": "string"});
                    properties["expected_brief_revision"] =
                        json!({"type": "integer", "minimum": 1});
                    "Save a team-scoped update in the approved channel."
                } else {
                    properties["base_commit"] = json!({"type": "string"});
                    properties["checkout_dirty"] = json!({"type": "boolean"});
                    "Save an update to a task in your approved workspace."
                };
                (
                    description,
                    properties,
                    json!(["task_id", "operation_id", "kind", "text"]),
                )
            }
        };
        json!({"name": self.name(), "description": description,
            "inputSchema": {"type": "object", "properties": properties, "required": required,
                            "additionalProperties": false},
            "annotations": {"readOnlyHint": matches!(self, Self::Resume | Self::Shared)}})
    }

    fn call(self, session: &str, mut input: Value) -> Value {
        if matches!(self, Self::Shared) && input.get("after").is_none() {
            input["after"] = json!(0);
        }
        match service::task_memory(self.command(), session, input) {
            Ok(mut envelope) if envelope["ok"] == true => {
                if matches!(self, Self::Resume | Self::Shared) {
                    envelope = crate::task_checkout::annotate_response(
                        envelope,
                        matches!(self, Self::Shared),
                    );
                }
                result(envelope["data"].take(), false)
            }
            Ok(mut envelope) => result(envelope["error"].take(), true),
            Err(error) => transport_error(error),
        }
    }
}

fn transport_error(error: service::ServiceError) -> Value {
    let error = match error {
        service::ServiceError::ClientTimeout {
            command,
            operation_id,
        }
        | service::ServiceError::Ended {
            command,
            operation_id,
        } => crate::domain::ErrorBody::remote_pending(&command, operation_id.as_deref()),
        _ => crate::domain::ErrorBody::new(
            "service_unavailable",
            true,
            "The local Postquay service could not answer.",
        ),
    };
    result(error.to_json(), true)
}

fn result(value: Value, error: bool) -> Value {
    json!({"content": [{"type": "text", "text": value.to_string()}], "isError": error})
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[derive(PartialEq, Eq)]
enum State {
    Start,
    Negotiated,
    Ready,
}

pub fn serve(session: &str, mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut state = State::Start;
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut input)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        if line.len() as u64 > MAX_LINE {
            serde_json::to_writer(
                &mut output,
                &rpc_error(Value::Null, -32600, "MCP request exceeds the line limit."),
            )?;
            output.write_all(b"\n")?;
            return output.flush();
        }
        let response = match serde_json::from_slice::<Value>(&line) {
            Ok(request) => respond(session, &mut state, request),
            Err(_) => Some(rpc_error(Value::Null, -32700, "Invalid JSON.")),
        };
        if let Some(response) = response {
            serde_json::to_writer(&mut output, &response)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

fn respond(session: &str, state: &mut State, request: Value) -> Option<Value> {
    let method = request["method"].as_str();
    if request["jsonrpc"] != "2.0" || method.is_none() {
        return Some(rpc_error(Value::Null, -32600, "Invalid MCP request."));
    }
    let method = method?;
    let Some(id) = request.get("id").cloned() else {
        if *state == State::Negotiated && method == "notifications/initialized" {
            *state = State::Ready;
        }
        return None;
    };
    if !id.is_string() && !id.is_number() {
        return Some(rpc_error(Value::Null, -32600, "Invalid request ID."));
    }
    let params = &request["params"];
    let value = match method {
        "initialize" if *state == State::Start => {
            let Some(offered) = params["protocolVersion"].as_str() else {
                return Some(rpc_error(id, -32602, "Specify a protocol version."));
            };
            let version = match offered {
                "2024-11-05" | "2025-03-26" | "2025-06-18" | VERSION => offered,
                _ => VERSION,
            };
            *state = State::Negotiated;
            json!({"protocolVersion": version, "capabilities": {"tools": {}},
                  "serverInfo": {"name": "postquay", "version": env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" if *state == State::Ready => {
            if !params["cursor"].is_null() {
                return Some(rpc_error(id, -32602, "The tool list has one page."));
            }
            let memory = Tool::ALL.into_iter().map(Tool::definition);
            let agent = agent_tools::AgentTool::ALL
                .into_iter()
                .map(agent_tools::AgentTool::definition);
            json!({"tools": memory.chain(agent).collect::<Vec<_>>()})
        }
        "tools/call" if *state == State::Ready => {
            let Some(name) = params["name"].as_str() else {
                return Some(rpc_error(id, -32602, "Specify a Postquay tool."));
            };
            let empty = serde_json::Map::new();
            let args = match params.get("arguments") {
                None => &empty,
                Some(value) => match value.as_object() {
                    Some(args) => args,
                    None => {
                        return Some(rpc_error(id, -32602, "Tool arguments must be an object."));
                    }
                },
            };
            if let Some(tool) = Tool::ALL.into_iter().find(|tool| tool.name() == name) {
                tool.call(session, Value::Object(args.clone()))
            } else if let Some(tool) = agent_tools::AgentTool::ALL
                .into_iter()
                .find(|tool| tool.name() == name)
            {
                tool.call(session, args.clone())
            } else {
                return Some(rpc_error(id, -32602, "Unknown Postquay tool."));
            }
        }
        "initialize" | "tools/list" | "tools/call" => {
            return Some(rpc_error(id, -32600, "Complete MCP initialization first."));
        }
        _ => return Some(rpc_error(id, -32601, "Unknown MCP method.")),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": value}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_both_agent_and_memory_contracts() {
        let mut state = State::Ready;
        let reply = respond(
            "synthetic",
            &mut state,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        )
        .unwrap();
        let tools = reply["result"]["tools"].as_array().unwrap();
        let names = tools
            .iter()
            .map(|definition| definition["name"].as_str().unwrap())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            names.len(),
            Tool::ALL.len() + agent_tools::AgentTool::ALL.len()
        );
        assert!(names.contains("postquay_memory_resume"));
        assert!(names.contains("postquay_brief"));
        assert!(names.contains("postquay_approval_request"));
    }

    #[test]
    fn a_lost_memory_reply_preserves_write_retry_information() {
        let operation = uuid::Uuid::new_v4().to_string();
        let write = transport_error(service::ServiceError::Ended {
            command: "memory_append".into(),
            operation_id: Some(operation.clone()),
        });
        let read = transport_error(service::ServiceError::ClientTimeout {
            command: "memory_resume".into(),
            operation_id: None,
        });
        let decode = |reply: Value| {
            assert_eq!(reply["isError"], true);
            serde_json::from_str::<Value>(reply["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let write_error = decode(write);
        assert_eq!(write_error["code"], "remote_unavailable");
        assert_eq!(write_error["retryable"], true);
        assert_eq!(write_error["details"]["may_have_happened"], true);
        assert_eq!(write_error["operation_id"], operation);
        let read_error = decode(read);
        assert_eq!(read_error["retryable"], true);
        assert!(read_error["details"].is_null());
    }
}
