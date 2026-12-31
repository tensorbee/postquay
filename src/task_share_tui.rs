//! A keyboard flow for previewing and explicitly sharing one task.
use crate::{
    service,
    task_tui::{terminal_text, text},
};
use crossterm::event::{KeyCode, KeyEvent};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::mpsc, thread};
use uuid::Uuid;

enum View {
    Destination,
    Updates,
    Preview {
        choice: Value,
        plan: Value,
        confirmation: String,
        scroll: u16,
    },
    Publishing {
        input: Value,
        receiver: mpsc::Receiver<Result<Value, service::ServiceError>>,
    },
    RetryConfirmation {
        input: Value,
    },
    Result {
        message: String,
    },
}

pub(crate) struct SharePanel {
    binding: String,
    task: String,
    operation: String,
    destinations: Vec<Value>,
    updates: Vec<Value>,
    destination_index: usize,
    update_index: usize,
    selected: HashSet<String>,
    view: View,
    pub(crate) notice: String,
}

impl SharePanel {
    pub(crate) fn open(binding: &str, detail: &Value) -> Self {
        let mut panel = Self {
            binding: binding.to_owned(),
            task: detail["task_id"].as_str().unwrap_or_default().to_owned(),
            operation: Uuid::new_v4().to_string(),
            destinations: Vec::new(),
            updates: detail["events"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|event| event["kind"] != "created")
                .take(15)
                .cloned()
                .collect(),
            destination_index: 0,
            update_index: 0,
            selected: HashSet::new(),
            view: View::Destination,
            notice: String::new(),
        };
        if let Some(result) = panel.request("task_operator_share_destinations", json!({})) {
            panel.destinations = result["destinations"]
                .as_array()
                .cloned()
                .unwrap_or_default();
        }
        panel
    }

    fn request(&mut self, command: &str, input: Value) -> Option<Value> {
        match service::task_operator(command, &self.binding, input) {
            Ok(value) if value["ok"] == true => {
                self.notice.clear();
                Some(value["data"].clone())
            }
            Ok(value) => {
                self.notice = text(&value["error"], "description");
                None
            }
            Err(_) => {
                self.notice = "The local service could not answer.".to_owned();
                None
            }
        }
    }

    fn preview(&mut self) {
        let Some(target) = self.destinations.get(self.destination_index) else {
            return;
        };
        let event_ids = self
            .updates
            .iter()
            .filter_map(|event| event["event_id"].as_str())
            .filter(|id| self.selected.contains(*id))
            .collect::<Vec<_>>();
        let choice = json!({
            "operation_id": self.operation,
            "task_id": self.task,
            "destination_binding": target["binding_id"],
            "event_ids": event_ids,
        });
        if let Some(plan) = self.request("task_operator_share_preview", choice.clone()) {
            self.view = View::Preview {
                choice,
                plan,
                confirmation: String::new(),
                scroll: 0,
            };
        }
    }

    fn publish(&mut self, input: Value) {
        let binding = self.binding.clone();
        let request = input.clone();
        let (sender, receiver) = mpsc::channel();
        if thread::Builder::new()
            .name("task-share".to_owned())
            .spawn(move || {
                let _ = sender.send(service::task_operator(
                    "task_operator_share_confirm",
                    &binding,
                    request,
                ));
            })
            .is_ok()
        {
            self.notice.clear();
            self.view = View::Publishing { input, receiver };
        } else {
            self.notice = "Could not start sharing. Try again.".to_owned();
        }
    }

    pub(crate) fn poll(&mut self) {
        let View::Publishing { input, receiver } = &self.view else {
            return;
        };
        match receiver.try_recv() {
            Err(mpsc::TryRecvError::Empty) => {}
            Ok(Ok(value)) if value["ok"] == true => {
                let message = if value["data"]["sync_state"] == "pending_sync" {
                    "Saved here · pending sync. Refresh the task to check server confirmation."
                } else {
                    "Shared. The server confirmed this task."
                };
                self.view = View::Result {
                    message: message.to_owned(),
                };
            }
            Ok(Ok(value))
                if !matches!(
                    value["error"]["code"].as_str(),
                    Some("uncertain_outcome" | "remote_pending" | "service_unavailable")
                ) =>
            {
                self.view = View::Result {
                    message: text(&value["error"], "description"),
                };
            }
            _ => {
                self.view = View::RetryConfirmation {
                    input: input.clone(),
                }
            }
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> bool {
        match &mut self.view {
            View::Destination => match key.code {
                KeyCode::Esc => return false,
                KeyCode::Up => self.destination_index = self.destination_index.saturating_sub(1),
                KeyCode::Down => {
                    self.destination_index =
                        (self.destination_index + 1).min(self.destinations.len().saturating_sub(1))
                }
                KeyCode::Enter if !self.destinations.is_empty() => self.view = View::Updates,
                _ => {}
            },
            View::Updates => match key.code {
                KeyCode::Esc => self.view = View::Destination,
                KeyCode::Up => self.update_index = self.update_index.saturating_sub(1),
                KeyCode::Down => {
                    self.update_index =
                        (self.update_index + 1).min(self.updates.len().saturating_sub(1))
                }
                KeyCode::Char(' ') => {
                    if let Some(id) = self
                        .updates
                        .get(self.update_index)
                        .and_then(|event| event["event_id"].as_str())
                        && !self.selected.remove(id)
                    {
                        self.selected.insert(id.to_owned());
                    }
                }
                KeyCode::Enter => self.preview(),
                _ => {}
            },
            View::Preview {
                choice,
                plan,
                confirmation,
                scroll,
            } => match key.code {
                KeyCode::Esc => self.view = View::Updates,
                KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Down => *scroll = scroll.saturating_add(1),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(8),
                KeyCode::PageDown => *scroll = scroll.saturating_add(8),
                KeyCode::Backspace => {
                    confirmation.pop();
                }
                KeyCode::Char(c) if c.is_ascii_uppercase() && confirmation.len() < 5 => {
                    confirmation.push(c)
                }
                KeyCode::Enter if confirmation == "SHARE" => {
                    let input = json!({"choice": choice, "digest": plan["digest"], "confirm": confirmation});
                    self.publish(input);
                }
                _ => {}
            },
            View::Publishing { .. } => {}
            View::RetryConfirmation { .. } if key.code == KeyCode::Esc => return false,
            View::RetryConfirmation { input } if key.code == KeyCode::Enter => {
                let input = input.clone();
                self.publish(input);
            }
            View::RetryConfirmation { .. } => {}
            View::Result { .. } if matches!(key.code, KeyCode::Esc | KeyCode::Enter) => {
                return false;
            }
            View::Result { .. } => {}
        }
        true
    }

    pub(crate) fn body(&self, height: u16) -> (String, &'static str, u16) {
        match &self.view {
            View::Destination => {
                let visible = height.saturating_sub(3).max(1) as usize;
                let first = self
                    .destination_index
                    .saturating_add(1)
                    .saturating_sub(visible);
                let destinations = self
                    .destinations
                    .iter()
                    .enumerate()
                    .skip(first)
                    .take(visible)
                    .map(|(index, target)| {
                        let marker = if index == self.destination_index {
                            ">"
                        } else {
                            " "
                        };
                        format!(
                            "{marker} {} / {} · {}",
                            text(target, "profile"),
                            text(target, "channel"),
                            text(target, "agent")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(
                        "
",
                    );
                let body = if destinations.is_empty() {
                    "No running remote project bindings. Create or join a remote project and bind its workspace first.".to_owned()
                } else {
                    format!(
                        "Choose the channel to receive this task.

{destinations}"
                    )
                };
                (body, "↑/↓ Choose channel  Enter Continue  Esc Task", 0)
            }
            View::Updates => {
                let visible = height.saturating_sub(3).max(1) as usize;
                let first = self.update_index.saturating_add(1).saturating_sub(visible);
                let rows = self
                    .updates
                    .iter()
                    .enumerate()
                    .skip(first)
                    .take(visible)
                    .map(|(index, event)| {
                        let marker = if index == self.update_index { ">" } else { " " };
                        let checked = event["event_id"]
                            .as_str()
                            .is_some_and(|id| self.selected.contains(id));
                        let summary = text(event, "text")
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .chars()
                            .take(40)
                            .collect::<String>();
                        format!(
                            "{marker} [{}] {} · {summary}",
                            if checked { "x" } else { " " },
                            text(event, "kind")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(
                        "
",
                    );
                (
                    format!(
                        "The brief is included. Choose any saved updates to include.

{rows}"
                    ),
                    "↑/↓ Choose   Space Select   Enter Preview   Esc Back",
                    0,
                )
            }
            View::Preview {
                plan,
                confirmation,
                scroll,
                ..
            } => {
                let mut lines = vec![format!(
                    "Share with {} / {}",
                    text(plan, "profile"),
                    text(plan, "channel")
                )];
                for record in plan["records"].as_array().into_iter().flatten() {
                    lines.push(String::new());
                    lines.push(match record["title"].as_str() {
                        Some(title) => format!("Brief · {}", terminal_text(title)),
                        None => text(record, "kind"),
                    });
                    lines.push(text(record, "text"));
                    if let Some(author) = record["source_agent"].as_str() {
                        lines.push(format!("Recorded by {}", terminal_text(author)));
                    }
                    if let Some(commit) = record["commit"].as_str() {
                        lines.push(format!("Commit {}", terminal_text(commit)));
                    }
                    if let Some(dirty) = record["dirty"].as_bool() {
                        lines.push(
                            if dirty {
                                "Saved with local edits"
                            } else {
                                "Saved from a clean checkout"
                            }
                            .to_owned(),
                        );
                    }
                    for reference in record["references"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        lines.push(terminal_text(reference));
                    }
                }
                lines.push(String::new());
                lines.push(format!("Type SHARE to confirm: {confirmation}"));
                (
                    lines.join(
                        "
",
                    ),
                    "↑/↓ Scroll  PgUp/PgDn  Type SHARE · Enter  Esc Back",
                    *scroll,
                )
            }
            View::Publishing { .. } => (
                "Waiting for the server to confirm this share…".to_owned(),
                "",
                0,
            ),
            View::RetryConfirmation { .. } => (
                "The confirmation reply is unavailable. Retry the approved share or return to the task to check its saved state.".to_owned(),
                "Enter Retry confirmation   Esc Return to task",
                0,
            ),
            View::Result { message } => (message.clone(), "Enter or Esc Return to task", 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_reply_keeps_the_original_share_confirmation_in_the_panel() {
        let input = json!({
            "choice": {"operation_id": "original", "event_ids": ["selected"]},
            "digest": "approved",
            "confirm": "SHARE",
        });
        let (sender, receiver) = mpsc::channel();
        let mut panel = SharePanel {
            binding: "binding".to_owned(),
            task: "task".to_owned(),
            operation: "original".to_owned(),
            destinations: Vec::new(),
            updates: Vec::new(),
            destination_index: 0,
            update_index: 0,
            selected: HashSet::new(),
            view: View::Publishing {
                input: input.clone(),
                receiver,
            },
            notice: String::new(),
        };
        drop(sender);
        panel.poll();
        let View::RetryConfirmation { input: retained } = &panel.view else {
            panic!("the panel must keep the approval for an exact retry");
        };
        assert_eq!(retained, &input);
        assert!(panel.body(20).1.contains("Enter Retry confirmation"));
        assert!(!panel.key(KeyEvent::new(
            KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE
        )));
    }
}
