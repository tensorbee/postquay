//! Keyboard-driven local task setup for the workspace's approved binding.
use crate::{service, task_memory, terminal};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::widgets::{Block, Paragraph, Wrap};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

enum View {
    Tasks,
    Task,
    New {
        title: String,
        goal: String,
        editing_goal: bool,
        operation: String,
    },
}

struct Panel {
    view: View,
    binding: String,
    project: String,
    tasks: Vec<Value>,
    selected: Option<String>,
    after: Option<String>,
    next_after: Option<String>,
    detail: Value,
    notice: String,
    scroll: u16,
}

fn terminal_text(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            *c == '\n'
                || (!c.is_control()
                    && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        })
        .collect()
}

fn text(value: &Value, key: &str) -> String {
    terminal_text(value[key].as_str().unwrap_or_default())
}

impl Panel {
    fn new(binding: String, project: String) -> Self {
        Self {
            view: View::Tasks,
            binding,
            project,
            tasks: Vec::new(),
            selected: None,
            after: None,
            next_after: None,
            detail: Value::Null,
            notice: String::new(),
            scroll: 0,
        }
    }

    fn request(&mut self, command: &str, body: Value) -> Option<Value> {
        match service::task_operator(command, &self.binding, body) {
            Ok(mut response) if response["ok"] == true => {
                self.notice.clear();
                if command == "task_operator_open"
                    && let Some(root) = response.pointer("/context/root").and_then(Value::as_str)
                {
                    let root = std::path::PathBuf::from(root);
                    crate::task_checkout::annotate(
                        &root,
                        Some(&self.binding),
                        &mut response["data"],
                    );
                }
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
        let Some(result) = self.request("task_operator_list", json!({"after": self.after})) else {
            return;
        };
        self.tasks = result["tasks"].as_array().cloned().unwrap_or_default();
        self.next_after = result["next_after"].as_str().map(str::to_owned);
        if !self
            .tasks
            .iter()
            .any(|task| task["task_id"].as_str() == self.selected.as_deref())
        {
            self.selected = self
                .tasks
                .first()
                .and_then(|task| task["task_id"].as_str())
                .map(str::to_owned);
        }
    }

    fn open_selected(&mut self) {
        let Some(task_id) = self.selected.clone() else {
            return;
        };
        if let Some(detail) = self.request("task_operator_open", json!({"task_id": task_id})) {
            self.detail = detail;
            self.view = View::Task;
            self.scroll = 0;
        }
    }

    fn move_selection(&mut self, next: bool) {
        let Some(index) = self
            .tasks
            .iter()
            .position(|task| task["task_id"].as_str() == self.selected.as_deref())
        else {
            return;
        };
        let index = if next {
            index
                .saturating_add(1)
                .min(self.tasks.len().saturating_sub(1))
        } else {
            index.saturating_sub(1)
        };
        self.selected = self.tasks[index]["task_id"].as_str().map(str::to_owned);
    }

    fn key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return true;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match &mut self.view {
            View::Tasks => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => return false,
                KeyCode::Up => self.move_selection(false),
                KeyCode::Down => self.move_selection(true),
                KeyCode::Enter => self.open_selected(),
                KeyCode::Char('r') => self.refresh(),
                KeyCode::PageDown if self.next_after.is_some() => {
                    self.after = self.next_after.clone();
                    self.refresh();
                }
                KeyCode::PageUp => {
                    self.after = None;
                    self.refresh();
                }
                KeyCode::Char('n') => {
                    self.notice.clear();
                    self.view = View::New {
                        title: String::new(),
                        goal: String::new(),
                        editing_goal: false,
                        operation: Uuid::new_v4().to_string(),
                    };
                }
                _ => {}
            },
            View::Task => match key.code {
                KeyCode::Esc => self.view = View::Tasks,
                KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
                KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
                _ => {}
            },
            View::New {
                title,
                goal,
                editing_goal,
                operation,
            } => match key.code {
                KeyCode::Esc => {
                    self.notice.clear();
                    self.view = View::Tasks;
                }
                KeyCode::Tab | KeyCode::BackTab => *editing_goal = !*editing_goal,
                KeyCode::Enter if !*editing_goal => *editing_goal = true,
                KeyCode::Enter => {
                    let input = json!({"title": title, "goal": goal, "operation_id": operation});
                    if let Some(receipt) = self.request("task_operator_create", input) {
                        self.view = View::Tasks;
                        self.after = None;
                        self.refresh();
                        self.selected = receipt["task_id"].as_str().map(str::to_owned);
                        self.open_selected();
                    }
                }
                KeyCode::Backspace => {
                    if *editing_goal {
                        goal.pop();
                    } else {
                        title.pop();
                    }
                }
                KeyCode::Char(character)
                    if !character.is_control()
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
                        && title.len() + goal.len() + character.len_utf8()
                            <= task_memory::MAX_BYTES =>
                {
                    if *editing_goal {
                        goal.push(character);
                    } else if title.len() + character.len_utf8() <= 256 {
                        title.push(character);
                    }
                }
                _ => {}
            },
        }
        true
    }

    fn draw(&self, frame: &mut Frame<'_>) {
        let rows = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(frame.area());
        frame.render_widget(
            Paragraph::new(format!("Tasks · {}", terminal_text(&self.project))),
            rows[0],
        );
        let (body, controls, scroll) = match &self.view {
            View::Tasks => {
                let visible = rows[1].height.saturating_sub(2).max(1) as usize;
                let selected = self
                    .tasks
                    .iter()
                    .position(|task| task["task_id"].as_str() == self.selected.as_deref())
                    .unwrap_or(0);
                let first = selected.saturating_add(1).saturating_sub(visible);
                let entries = self
                    .tasks
                    .iter()
                    .skip(first)
                    .take(visible)
                    .map(|task| {
                        let marker = if task["task_id"].as_str() == self.selected.as_deref() {
                            ">"
                        } else {
                            " "
                        };
                        format!(
                            "{marker} {}  {}",
                            text(task, "title").replace('\n', " "),
                            text(task, "saved_at")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let body = if entries.is_empty() {
                    "No tasks yet. Press n to save a brief.".to_owned()
                } else {
                    entries
                };
                (
                    body,
                    "↑/↓ Choose  Enter Resume  n New  r Refresh  PgUp/PgDn  Esc Exit",
                    0,
                )
            }
            View::Task => {
                let brief = &self.detail["brief"];
                let mut lines = vec![
                    text(brief, "title"),
                    text(brief, "goal"),
                    String::new(),
                    format!("Task ID {}", text(&self.detail, "task_id")),
                    format!("Checkout · {}", text(&self.detail["checkout"], "state")),
                ];
                lines.push(
                    match self.detail["latest_check"].as_str() {
                        Some("current_claim") => "The last saved check matches this checkout.",
                        Some("needs_rerun") => {
                            "Run the last saved check again before relying on it."
                        }
                        _ => "The latest check for this worktree is unverified.",
                    }
                    .to_owned(),
                );
                for proposal in self.detail["brief_proposals"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    lines.push(format!(
                        "Brief proposal from {} · {}",
                        text(proposal, "agent"),
                        text(proposal, "title")
                    ));
                    lines.push(text(proposal, "goal"));
                }
                for event in self.detail["events"].as_array().into_iter().flatten() {
                    if event["kind"] != "created" {
                        lines.push(format!(
                            "{} · {} · {}",
                            text(event, "saved_at"),
                            text(&event["author"], "agent"),
                            text(event, "kind")
                        ));
                        lines.push(text(event, "text"));
                    }
                }
                (lines.join("\n"), "↑/↓ Scroll  Esc Tasks", self.scroll)
            }
            View::New {
                title,
                goal,
                editing_goal,
                ..
            } => {
                let title_mark = if *editing_goal { " " } else { ">" };
                let goal_mark = if *editing_goal { ">" } else { " " };
                (
                    format!(
                        "{title_mark} Title\n{}\n\n{goal_mark} Goal\n{}",
                        terminal_text(title),
                        terminal_text(goal)
                    ),
                    "Tab Switch field  Enter Continue or save  Esc Cancel",
                    0,
                )
            }
        };
        let content = Paragraph::new(body)
            .block(Block::bordered())
            .scroll((scroll, 0));
        let content = if matches!(self.view, View::Tasks) {
            content
        } else {
            content.wrap(Wrap { trim: false })
        };
        frame.render_widget(content, rows[1]);
        let footer = if self.notice.is_empty() {
            controls.to_owned()
        } else {
            format!("{}\n{controls}", terminal_text(&self.notice))
        };
        frame.render_widget(Paragraph::new(footer), rows[2]);
    }
}

pub fn run(binding: String, project: String) -> Result<terminal::RunOutcome, terminal::Error> {
    let mut panel = Panel::new(binding, project);
    panel.refresh();
    terminal::run(true, false, |screen| {
        loop {
            if let Some(signal) = terminal::take_signal() {
                return Ok(terminal::RunOutcome::Signal(signal));
            }
            screen.draw(|frame| panel.draw(frame))?;
            if event::poll(Duration::from_millis(200))?
                && let Event::Key(key) = event::read()?
                && !panel.key(key)
            {
                return Ok(terminal::RunOutcome::Quit);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn tasks_view_shows_selection_and_keyboard_setup_at_the_compact_floor() {
        let mut terminal = Terminal::new(TestBackend::new(64, 20)).expect("terminal");
        let mut panel = Panel::new("binding".to_owned(), "Synthetic".to_owned());
        panel.tasks = vec![
            json!({"task_id":"first","title":"First task"}),
            json!({"task_id":"second","title":"Second task"}),
        ];
        panel.selected = Some("first".to_owned());
        assert!(panel.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
        assert_eq!(panel.selected.as_deref(), Some("second"));
        assert!(panel.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)));
        for character in "Saved task".chars() {
            assert!(panel.key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE)));
        }
        assert!(panel.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        terminal.draw(|frame| panel.draw(frame)).expect("draw");
        let screen = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains("Saved task"));
        assert!(screen.contains("Enter Continue or save"));
        assert!(panel.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(matches!(panel.view, View::Tasks));
        assert_eq!(panel.selected.as_deref(), Some("second"));
    }
}
