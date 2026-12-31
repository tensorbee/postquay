//! Operator panel for preferences scoped to this local user.
use crate::{personal_preferences, service};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};

enum View {
    List,
    Edit {
        preference: Option<String>,
        name: String,
        value: String,
        expected: i64,
        pinned: bool,
        value_field: bool,
    },
    Remove {
        preference: String,
        name: String,
        revision: i64,
    },
}

pub(crate) struct Preferences {
    view: View,
    entries: Vec<Value>,
    selected: usize,
    pub(crate) notice: String,
}

impl Preferences {
    pub(crate) fn open() -> Self {
        let mut panel = Self {
            view: View::List,
            entries: Vec::new(),
            selected: 0,
            notice: String::new(),
        };
        panel.refresh(None);
        panel
    }

    fn request(&mut self, command: &str, input: Value) -> Option<Value> {
        match service::personal_preferences(command, input) {
            Ok(reply) if reply["ok"] == true => {
                self.notice.clear();
                Some(reply["data"].clone())
            }
            Ok(reply) => {
                self.notice = crate::task_tui::text(&reply["error"], "description");
                None
            }
            Err(_) => {
                self.notice = "The local service could not answer. Try again.".to_owned();
                None
            }
        }
    }

    fn refresh(&mut self, preference: Option<&str>) {
        let selected = preference.map(str::to_owned).or_else(|| {
            self.entries.get(self.selected)?["preference_id"]
                .as_str()
                .map(str::to_owned)
        });
        let Some(result) = self.request("personal_preferences_list", json!({})) else {
            return;
        };
        self.entries = result["preferences"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        self.selected = selected
            .and_then(|id| {
                self.entries
                    .iter()
                    .position(|entry| entry["preference_id"] == id)
            })
            .unwrap_or_else(|| self.selected.min(self.entries.len().saturating_sub(1)));
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> bool {
        match &mut self.view {
            View::List => match key.code {
                KeyCode::Esc => return false,
                KeyCode::Up => self.selected = self.selected.saturating_sub(1),
                KeyCode::Down => {
                    self.selected = (self.selected + 1).min(self.entries.len().saturating_sub(1))
                }
                KeyCode::Char('r') => self.refresh(None),
                KeyCode::Char('n') => {
                    self.view = View::Edit {
                        preference: None,
                        name: String::new(),
                        value: String::new(),
                        expected: 0,
                        pinned: false,
                        value_field: false,
                    };
                }
                KeyCode::Enter | KeyCode::Char('p') | KeyCode::Char('d') => {
                    let Some(entry) = self.entries.get(self.selected) else {
                        return true;
                    };
                    let Some(name) = entry["name"].as_str().map(str::to_owned) else {
                        return true;
                    };
                    let Some(preference) = entry["preference_id"].as_str().map(str::to_owned)
                    else {
                        return true;
                    };
                    let revision = entry["revision"].as_i64().unwrap_or(0);
                    let value = entry["value"].as_str().unwrap_or_default().to_owned();
                    let pinned = entry["pinned"] == true;
                    match key.code {
                        KeyCode::Enter => {
                            self.view = View::Edit {
                                preference: Some(preference), name, value, expected: revision, pinned, value_field: true,
                            };
                        }
                        KeyCode::Char('p') => {
                            if self.request("personal_preferences_save", json!({
                                "preference_id": preference, "name": name, "value": value, "expected_revision": revision, "pinned": !pinned,
                            })).is_some() {
                                self.refresh(Some(&preference));
                            }
                        }
                        _ => self.view = View::Remove { preference, name, revision },
                    }
                }
                _ => {}
            },
            View::Edit {
                preference,
                name,
                value,
                expected,
                pinned,
                value_field,
            } => match key.code {
                KeyCode::Esc => {
                    self.notice.clear();
                    self.view = View::List;
                }
                KeyCode::Tab | KeyCode::BackTab if *expected == 0 => *value_field = !*value_field,
                KeyCode::Enter if !*value_field => *value_field = true,
                KeyCode::Enter => {
                    let input = json!({
                        "preference_id": preference, "name": name, "value": value, "expected_revision": expected, "pinned": pinned,
                    });
                    if let Some(saved) = self.request("personal_preferences_save", input) {
                        self.view = View::List;
                        self.refresh(saved["preference_id"].as_str());
                    }
                }
                KeyCode::Backspace => {
                    if *value_field {
                        value.pop();
                    } else {
                        name.pop();
                    }
                }
                KeyCode::Char(c)
                    if !c.is_control()
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
                {
                    let (field, limit) = if *value_field {
                        (value, personal_preferences::VALUE_BYTES)
                    } else {
                        (name, personal_preferences::NAME_BYTES)
                    };
                    if field.len() + c.len_utf8() <= limit {
                        field.push(c);
                    }
                }
                _ => {}
            },
            View::Remove {
                preference,
                revision,
                ..
            } => match key.code {
                KeyCode::Esc => {
                    self.notice.clear();
                    self.view = View::List;
                }
                KeyCode::Enter => {
                    let input = json!({"preference_id": preference, "revision": revision});
                    if self.request("personal_preferences_remove", input).is_some() {
                        self.view = View::List;
                        self.refresh(None);
                        self.notice = "Preference removed.".to_owned();
                    }
                }
                _ => {}
            },
        }
        true
    }

    pub(crate) fn body(&self, height: u16) -> (String, &'static str) {
        use crate::task_tui::{terminal_text, text};
        match &self.view {
            View::List if self.entries.is_empty() => (
                "Personal preferences stay on this device.\nPress n to add a preference."
                    .to_owned(),
                "n New   r Refresh   Esc Back",
            ),
            View::List => {
                let list_len = height.saturating_div(2).max(1) as usize;
                let first = self.selected.saturating_add(1).saturating_sub(list_len);
                let body = self
                    .entries
                    .iter()
                    .enumerate()
                    .skip(first)
                    .take(list_len)
                    .map(|(index, entry)| {
                        let marker = if index == self.selected { ">" } else { " " };
                        let pin = if entry["pinned"] == true {
                            " [pinned]"
                        } else {
                            ""
                        };
                        let value: String = text(entry, "value").chars().take(42).collect();
                        format!("{marker} {}{pin}\n  {value}", text(entry, "name"))
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                (
                    body,
                    "↑/↓ Select  Enter View/Edit  n New  p Pin  d Remove  Esc Back",
                )
            }
            View::Edit {
                name,
                value,
                value_field,
                ..
            } => {
                let title = if *value_field { " " } else { ">" };
                let body = if *value_field { ">" } else { " " };
                (
                    format!(
                        "{title} Name\n{}\n\n{body} Value\n{}",
                        terminal_text(name),
                        terminal_text(value)
                    ),
                    "Tab Switch field   Enter Continue or save   Esc Cancel",
                )
            }
            View::Remove { name, .. } => (
                format!(
                    "Remove this personal preference?\n\n{}",
                    terminal_text(name)
                ),
                "Enter Remove   Esc Cancel",
            ),
        }
    }
}
