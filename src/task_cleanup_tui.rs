//! Keyboard controls for an explicitly selected shared task.
use crate::{service, task_tui::text};
use crossterm::event::{KeyCode, KeyEvent};
use serde_json::{Value, json};

pub struct CleanupPanel {
    binding: String,
    task: String,
    label: String,
    status: Value,
    preview: Option<Value>,
    confirmation: String,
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
            notice: String::new(),
        };
        panel.refresh();
        panel
    }

    fn request(&mut self, command: &str, input: Value) -> Option<Value> {
        match service::task_operator(command, &self.binding, input) {
            Ok(response) if response["ok"] == true => {
                self.notice.clear();
                Some(response["data"].clone())
            }
            Ok(response) => {
                self.notice = text(&response["error"], "description");
                None
            }
            Err(_) => {
                self.notice = "The local service could not answer. Try again.".to_owned();
                None
            }
        }
    }

    fn refresh(&mut self) {
        if let Some(status) = self.request(
            "task_operator_shared_manage",
            json!({"task_id": self.task, "action": "status"}),
        ) {
            self.status = status;
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> bool {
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
                    let command = if self.confirmation == "EVICT" {
                        "task_operator_shared_evict"
                    } else {
                        "task_operator_shared_manage"
                    };
                    let mut input = json!({
                        "task_id": self.task, "preview": preview["preview"], "confirm": self.confirmation,
                    });
                    if self.confirmation == "RETIRE" {
                        input["action"] = json!("retire");
                    }
                    self.preview = None;
                    self.confirmation.clear();
                    if let Some(result) = self.request(command, input) {
                        if result["evicted"] == true {
                            self.notice = "This device's cached copy was evicted.".to_owned();
                        } else {
                            self.status = result;
                            self.notice = "Shared task retired.".to_owned();
                        }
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
                if let Some(status) = self.request(
                    "task_operator_shared_manage",
                    json!({"task_id": self.task, "action": action}),
                ) {
                    self.status = status;
                }
            }
            KeyCode::Char('d')
                if self.status["archived"] == true && self.status["can_manage"] == true =>
            {
                self.preview = self.request(
                    "task_operator_shared_manage",
                    json!({"task_id": self.task, "action": "preview"}),
                );
            }
            KeyCode::Char('e') if self.status["archived"] == true => {
                self.preview =
                    self.request("task_operator_shared_evict", json!({"task_id": self.task}));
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
