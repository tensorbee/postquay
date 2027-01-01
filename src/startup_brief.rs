//! Workstation-only startup briefing adapter for Codex and Claude Code.
use crate::{focused_briefing::Focus, service};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;
use uuid::Uuid;

const MAX_DELIVERED: usize = 16;
const MAX_EVENT_BYTES: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Host {
    Codex,
    ClaudeCode,
}

impl Host {
    pub(crate) fn program(program: &str) -> Option<Self> {
        match Path::new(program).file_name()?.to_str()? {
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::ClaudeCode),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub host: Host,
    pub focus: Focus,
    pub shared: bool,
}

impl Settings {
    pub(crate) fn valid(&self) -> bool {
        self.focus.task_id.is_some() && self.focus.validate() && !self.focus.view.requested()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Callback {
    host: Host,
    host_session: String,
    revision: Option<String>,
}

#[derive(Deserialize)]
struct HookEvent {
    hook_event_name: String,
    session_id: String,
    source: String,
}

pub(crate) struct Startup {
    settings: Settings,
    identity: Option<Uuid>,
    delivered: BTreeSet<String>,
}

impl Startup {
    pub(crate) fn new(settings: Settings) -> Self {
        Self {
            settings,
            identity: None,
            delivered: BTreeSet::new(),
        }
    }

    pub(crate) fn callback(&mut self, callback: Callback) -> Value {
        let identity = Uuid::parse_str(&callback.host_session).ok();
        if callback.host != self.settings.host
            || identity.is_none()
            || self
                .identity
                .is_some_and(|existing| Some(existing) != identity)
        {
            return json!({});
        }
        self.identity = identity;
        match callback.revision {
            None => json!({"settings": self.settings}),
            Some(revision)
                if revision.len() == 64
                    && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && self.delivered.len() < MAX_DELIVERED =>
            {
                json!({"deliver": self.delivered.insert(revision.to_ascii_lowercase())})
            }
            Some(_) => json!({}),
        }
    }
}

fn startup_packet(session: &str, host: Host, event: HookEvent) -> Option<Value> {
    if event.hook_event_name != "SessionStart"
        || !matches!(event.source.as_str(), "startup" | "resume")
        || Uuid::parse_str(&event.session_id).is_err()
    {
        return None;
    }
    let request = |revision: Option<&str>| {
        let response = service::task_memory(
            "memory_startup",
            session,
            json!({
                "host":host,"host_session":event.session_id,"revision":revision,
            }),
        )
        .ok()?;
        (response["ok"] == true).then(|| response["data"].clone())
    };
    let options: Settings = serde_json::from_value(request(None)?["settings"].clone()).ok()?;
    let packet = if options.shared {
        service::fleet_agent(session, json!({"kind":"brief","focus":options.focus})).ok()?
    } else {
        let resume = service::task_memory("memory_resume", session, json!({
            "task_id":options.focus.task_id, "review_id":options.focus.review_id, "focused":true,
        })).ok()?;
        crate::task_checkout::annotate_response(resume, false)
    };
    if packet["ok"] != true {
        return None;
    }
    let revision = packet["data"]["focused_briefing"]["context_revision"].as_str()?;
    (request(Some(revision))?["deliver"] == true).then(|| packet["data"].clone())
}

pub(crate) fn run(session: Option<&str>, host: Host) -> ExitCode {
    let mut input = Vec::new();
    let accepted = io::stdin()
        .take(MAX_EVENT_BYTES + 1)
        .read_to_end(&mut input)
        .is_ok()
        && input.len() as u64 <= MAX_EVENT_BYTES;
    let output = accepted
        .then(|| serde_json::from_slice(&input).ok())
        .flatten()
        .and_then(|event| startup_packet(session?, host, event))
        .map(|data| {
            json!({
                "hookSpecificOutput":{
                    "hookEventName":"SessionStart",
                    "additionalContext":crate::cli::briefing_markdown(&data),
                }
            })
        })
        .unwrap_or_else(|| json!({}));
    println!("{output}");
    ExitCode::SUCCESS
}
