//! Keyboard controls for an explicitly selected shared task.
use crate::{service, task_tui::text};
use crossterm::event::{KeyCode, KeyEvent};
use serde_json::{Value, json};
use std::{sync::mpsc, thread};

enum Action {
    Status,
    Change,
    Preview,
    Retire,
    Evict,
}

struct Pending {
    action: Action,
    receiver: mpsc::Receiver<Result<Value, service::ServiceError>>,
}

pub struct CleanupPanel {
    binding: String,
    task: String,
    label: String,
    status: Value,
    preview: Option<Value>,
    confirmation: String,
    pending: Option<Pending>,
    pub notice: String,
}

impl CleanupPanel {
    pub fn open(binding: &str, task: &Value) -> Self {
        let mut panel = Self {
            binding: binding.to_owned(),
            task: text(task, "task_id"),
            label: text(task, "title"),
            status: Value::Null,
            preview: None,
            confirmation: String::new(),
            pending: None,
            notice: String::new(),
        };
        panel.refresh();
        panel
    }

    pub fn task_id(&self) -> &str {
        &self.task
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn request(&mut self, command: &'static str, input: Value, action: Action) -> bool {
        let binding = self.binding.clone();
        let (sender, receiver) = mpsc::channel();
        if thread::Builder::new()
            .name("task-cleanup".to_owned())
            .spawn(move || {
                let _ = sender.send(service::task_operator(command, &binding, input));
            })
            .is_err()
        {
            self.notice = "Could not start the shared task request. Try again.".to_owned();
            return false;
        }
        self.notice.clear();
        self.pending = Some(Pending { action, receiver });
        true
    }

    fn refresh(&mut self) {
        self.request(
            "task_operator_shared_manage",
            json!({"task_id": self.task, "action": "status"}),
            Action::Status,
        );
    }

    pub fn poll(&mut self) -> bool {
        let Some(pending) = &self.pending else {
            return false;
        };
        let result = pending.receiver.try_recv();
        if matches!(result, Err(mpsc::TryRecvError::Empty)) {
            return false;
        }
        let action = self.pending.take().expect("request is present").action;
        match result {
            Ok(Ok(response)) if response["ok"] == true => {
                let data = response["data"].clone();
                match action {
                    Action::Status | Action::Change => self.status = data,
                    Action::Preview => self.preview = Some(data),
                    Action::Retire => {
                        self.status = data;
                        self.notice = "Shared task retired.".to_owned();
                    }
                    Action::Evict => {
                        self.notice = "This device's cached copy was evicted.".to_owned();
                    }
                }
                true
            }
            Ok(Ok(response)) => {
                self.notice = text(&response["error"], "description");
                false
            }
            _ => {
                self.notice = match action {
                    Action::Status | Action::Preview => {
                        "The local service could not answer. Try again."
                    }
                    Action::Change | Action::Retire | Action::Evict => {
                        "The result could not be confirmed. Refresh before repeating the action."
                    }
                }
                .to_owned();
                false
            }
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> bool {
        if self.is_pending() {
            return key.code != KeyCode::Esc;
        }
        if let Some(preview) = &self.preview {
            match key.code {
                KeyCode::Esc => {
                    self.preview = None;
                    self.confirmation.clear();
                }
                KeyCode::Backspace => {
                    self.confirmation.pop();
                }
                KeyCode::Char(value)
                    if value.is_ascii_alphabetic() && self.confirmation.len() < 8 =>
                {
                    self.confirmation.push(value);
                }
                KeyCode::Enter if self.confirmation == text(preview, "confirm") => {
                    let (command, action) = if self.confirmation == "EVICT" {
                        ("task_operator_shared_evict", Action::Evict)
                    } else {
                        ("task_operator_shared_manage", Action::Retire)
                    };
                    let mut input = json!({
                        "task_id": self.task, "preview": preview["preview"], "confirm": self.confirmation,
                    });
                    if self.confirmation == "RETIRE" {
                        input["action"] = json!("retire");
                    }
                    if self.request(command, input, action) {
                        self.preview = None;
                        self.confirmation.clear();
                    }
                }
                _ => {}
            }
            return true;
        }
        match key.code {
            KeyCode::Esc => return false,
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('a')
                if self.status["retired"] == false && self.status["can_manage"] == true =>
            {
                let action = if self.status["archived"] == true {
                    "reopen"
                } else {
                    "archive"
                };
                self.request(
                    "task_operator_shared_manage",
                    json!({"task_id": self.task, "action": action}),
                    Action::Change,
                );
            }
            KeyCode::Char('d')
                if self.status["archived"] == true && self.status["can_manage"] == true =>
            {
                self.request(
                    "task_operator_shared_manage",
                    json!({"task_id": self.task, "action": "preview"}),
                    Action::Preview,
                );
            }
            KeyCode::Char('e') if self.status["archived"] == true => {
                self.request(
                    "task_operator_shared_evict",
                    json!({"task_id": self.task}),
                    Action::Preview,
                );
            }
            _ => {}
        }
        true
    }

    pub fn body(&self) -> (String, &'static str, u16) {
        let mut body = format!(
            "Shared task cleanup\n{}\nTask ID {}\n\n",
            self.label, self.task
        );
        if self.is_pending() {
            body.push_str("Waiting for the server. The request continues if you go back.");
            return (body, "Esc Shared tasks", 0);
        }
        if let Some(preview) = &self.preview {
            if preview["confirm"] == "EVICT" {
                body.push_str(
                    "Evict this device’s cached copy? The server retains the shared history.\n",
                );
            } else {
                body.push_str(&format!(
                    "Retire {} shared records? Other devices confirm removal after reading the retirement. Earlier copies and exports may still contain the records.\n",
                    preview["visible_records"]
                ));
            }
            body.push_str(&format!(
                "\nType {} to confirm: {}",
                text(preview, "confirm"),
                self.confirmation
            ));
            return (body, "Enter Confirm  Esc Cancel", 0);
        }
        let controls = if self.status["retired"] == true {
            let devices = self.status["devices"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            let unconfirmed = devices
                .iter()
                .filter(|device| device["confirmed_at"].is_null())
                .count();
            let suffix = if self.status["has_more_devices"] == true {
                " in the first page"
            } else {
                ""
            };
            body.push_str(&format!(
                "Retired\n{unconfirmed} devices unconfirmed{suffix}"
            ));
            "r Refresh  Esc Shared tasks"
        } else if self.status["archived"] == true {
            body.push_str("Archived · Shared updates are paused");
            if self.status["can_manage"] == true {
                "a Reopen  d Retire  e Evict here  r Refresh  Esc Back"
            } else {
                "e Evict here  r Refresh  Esc Back"
            }
        } else if self.status["retired"] == false {
            body.push_str("Active · Archive to enable cleanup");
            if self.status["can_manage"] == true {
                "a Archive  r Refresh  Esc Shared tasks"
            } else {
                "r Refresh  Esc Shared tasks"
            }
        } else {
            body.push_str("Server status unavailable");
            "r Retry  Esc Shared tasks"
        };
        (body, controls, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    #[test]
    fn a_slow_preview_keeps_back_available_and_waits_for_confirmation() {
        let (sender, receiver) = mpsc::channel();
        let mut panel = CleanupPanel {
            binding: "fixture".to_owned(),
            task: "task".to_owned(),
            label: "Synthetic shared task".to_owned(),
            status: json!({"archived": true, "retired": false, "can_manage": true}),
            preview: None,
            confirmation: String::new(),
            pending: Some(Pending {
                action: Action::Preview,
                receiver,
            }),
            notice: String::new(),
        };

        panel.poll();
        assert!(panel.body().0.contains("Waiting for the server"));
        for key in [KeyCode::Char('r'), KeyCode::Char('d'), KeyCode::Enter] {
            assert!(panel.key(KeyEvent::new(key, KeyModifiers::NONE)));
        }
        assert!(!panel.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(panel.is_pending());

        sender
            .send(Ok(
                json!({"ok": true, "data": {"confirm": "RETIRE", "visible_records": 2}}),
            ))
            .unwrap();
        panel.poll();
        assert!(!panel.is_pending());
        assert!(panel.body().0.contains("Retire 2 shared records?"));
        assert!(panel.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(!panel.is_pending(), "the preview still requires the phrase");
    }
}
