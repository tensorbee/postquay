//! Keyboard-driven local task setup for the workspace's approved binding.
use crate::{service, task_cleanup_tui::CleanupPanel, task_memory, terminal};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::widgets::{Block, Paragraph, Wrap};
use serde_json::{Value, json};
use std::{sync::mpsc, thread, time::Duration};
use uuid::Uuid;

enum View {
    Tasks,
    OpeningTask,
    Task,
    Share(crate::task_share_tui::SharePanel),
    Sync,
    Cleanup,
    Preferences(crate::preferences_tui::Preferences),
    Remove {
        preview: Value,
        confirmation: String,
    },
    New {
        title: String,
        goal: String,
        editing_goal: bool,
        operation: String,
    },
}

struct TaskRead {
    task: String,
    receiver: mpsc::Receiver<Result<Value, service::ServiceError>>,
}

struct Panel {
    view: View,
    binding: String,
    project: String,
    tasks: Vec<Value>,
    selected: Option<String>,
    shared_tasks: Vec<Value>,
    selected_shared: usize,
    cleanup: Option<CleanupPanel>,
    after: Option<String>,
    next_after: Option<String>,
    detail: Value,
    reading: Option<TaskRead>,
    notice: String,
    scroll: u16,
}

pub(crate) fn terminal_text(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            *c == '\n'
                || (!c.is_control()
                    && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        })
        .collect()
}

pub(crate) fn text(value: &Value, key: &str) -> String {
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
            shared_tasks: Vec::new(),
            selected_shared: 0,
            cleanup: None,
            after: None,
            next_after: None,
            detail: Value::Null,
            reading: None,
            notice: String::new(),
            scroll: 0,
        }
    }

    fn request(&mut self, command: &str, body: Value) -> Option<Value> {
        match service::task_operator(command, &self.binding, body) {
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
        let Some(task) = self.selected.clone() else {
            return;
        };
        if let Some(reading) = &self.reading {
            if reading.task == task {
                self.notice.clear();
                self.view = View::OpeningTask;
            } else {
                self.notice = "Another task is still opening.".to_owned();
            }
            return;
        }
        let binding = self.binding.clone();
        let input = json!({"task_id": task});
        let (sender, receiver) = mpsc::channel();
        if thread::Builder::new()
            .name("task-read".to_owned())
            .spawn(move || {
                let result = service::task_operator("task_operator_open", &binding, input)
                    .map(|response| crate::task_checkout::annotate_response(response, false));
                let _ = sender.send(result);
            })
            .is_err()
        {
            self.notice = "Could not start opening the task. Try again.".to_owned();
            return;
        }
        self.notice.clear();
        self.reading = Some(TaskRead { task, receiver });
        self.view = View::OpeningTask;
    }

    fn poll_task(&mut self) {
        let Some(reading) = &self.reading else { return };
        let result = reading.receiver.try_recv();
        if matches!(result, Err(mpsc::TryRecvError::Empty)) {
            return;
        }
        let reading = self.reading.take().expect("task read is present");
        if !matches!(self.view, View::OpeningTask) || self.selected.as_ref() != Some(&reading.task)
        {
            return;
        }
        self.view = if self.detail["task_id"] == reading.task {
            View::Task
        } else {
            View::Tasks
        };
        match result {
            Ok(Ok(response)) if response["ok"] == true => {
                self.detail = response["data"].clone();
                self.view = View::Task;
                self.scroll = 0;
            }
            Ok(Ok(response)) => self.notice = text(&response["error"], "description"),
            Err(_) | Ok(Err(_)) => {
                self.notice = "The local service could not answer. Try again.".to_owned();
            }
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
                KeyCode::Char('p') => self.open_preferences(),
                KeyCode::Char('h') => self.open_sync(),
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
            View::OpeningTask => {
                if key.code == KeyCode::Esc {
                    self.view = View::Tasks;
                }
            }
            View::Task => match key.code {
                KeyCode::Esc => {
                    self.view = View::Tasks;
                    self.refresh();
                }
                KeyCode::Char('r') => self.open_selected(),
                KeyCode::Char('a') => self.change_archive(),
                KeyCode::Char('s')
                    if self.detail["archived"] != true && self.detail["publication"].is_null() =>
                {
                    self.view = View::Share(crate::task_share_tui::SharePanel::open(
                        &self.binding,
                        &self.detail,
                    ));
                }
                KeyCode::Char('d') if self.detail["archived"] == true => self.preview_removal(),
                KeyCode::Char('p') => self.open_preferences(),
                KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
                KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
                _ => {}
            },
            View::Sync => match key.code {
                KeyCode::Char('r') => self.open_sync(),
                KeyCode::Esc => {
                    self.view = View::Tasks;
                    self.refresh();
                }
                KeyCode::Up => self.selected_shared = self.selected_shared.saturating_sub(1),
                KeyCode::Down => {
                    self.selected_shared =
                        (self.selected_shared + 1).min(self.shared_tasks.len().saturating_sub(1));
                }
                KeyCode::Enter => self.open_cleanup(),
                _ => {}
            },
            View::Cleanup => {
                let cleanup = self.cleanup.as_mut().expect("cleanup panel");
                if !cleanup.key(key) {
                    self.view = View::Sync;
                    if !cleanup.is_pending() {
                        self.open_sync();
                    }
                }
            }
            View::Share(panel) => {
                if !panel.key(key) {
                    self.open_selected();
                }
            }
            View::Preferences(panel) => {
                if !panel.key(key) {
                    if self.binding.is_empty() {
                        return false;
                    }
                    self.view = View::Tasks;
                    self.refresh();
                }
            }
            View::Remove {
                preview,
                confirmation,
            } => match key.code {
                KeyCode::Esc => self.view = View::Task,
                KeyCode::Backspace => {
                    confirmation.pop();
                }
                KeyCode::Enter if confirmation == "REMOVE" => {
                    let input = json!({
                        "task_id": preview["task_id"], "archive_revision": preview["archive_revision"],
                        "confirmation": confirmation,
                    });
                    if self.request("task_operator_remove", input).is_some() {
                        self.view = View::Tasks;
                        self.detail = Value::Null;
                        self.refresh();
                        self.notice = "Task removed from this device.".to_owned();
                    }
                }
                KeyCode::Char(c) if c.is_ascii_uppercase() && confirmation.len() < 6 => {
                    confirmation.push(c);
                }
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

    fn open_sync(&mut self) {
        if let Some(status) = self.request("task_operator_shared_status", json!({})) {
            let selected_id = self
                .shared_tasks
                .get(self.selected_shared)
                .and_then(|task| task["task_id"].as_str());
            let tasks = status["tasks"].as_array().cloned().unwrap_or_default();
            self.selected_shared = tasks
                .iter()
                .position(|task| task["task_id"].as_str() == selected_id)
                .unwrap_or_default();
            self.shared_tasks = tasks;
            self.view = View::Sync;
            self.scroll = 0;
        }
    }

    fn open_cleanup(&mut self) {
        let Some(task) = self.shared_tasks.get(self.selected_shared) else {
            return;
        };
        if let Some(panel) = &self.cleanup {
            if task["task_id"] == panel.task_id() {
                self.notice.clear();
                self.view = View::Cleanup;
                return;
            }
            if panel.is_pending() {
                self.notice = "Another shared task request is still running.".to_owned();
                return;
            }
        }
        self.notice.clear();
        self.cleanup = Some(CleanupPanel::open(&self.binding, task));
        self.view = View::Cleanup;
    }

    fn open_preferences(&mut self) {
        self.notice.clear();
        self.view = View::Preferences(crate::preferences_tui::Preferences::open());
    }

    fn change_archive(&mut self) {
        let archived = self.detail["archived"] == true;
        let input = json!({
            "task_id": self.detail["task_id"],
            "archive_revision": self.detail["archive_revision"],
            "archived": !archived,
        });
        if self.request("task_operator_archive", input).is_some() {
            self.open_selected();
            self.notice = if archived {
                "Task reopened."
            } else {
                "Task archived."
            }
            .to_owned();
        }
    }

    fn preview_removal(&mut self) {
        let input = json!({"task_id": self.detail["task_id"]});
        if let Some(preview) = self.request("task_operator_remove_preview", input) {
            self.view = View::Remove {
                preview,
                confirmation: String::new(),
            };
        }
    }

    fn draw(&self, frame: &mut Frame<'_>) {
        let rows = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(frame.area());
        frame.render_widget(
            Paragraph::new(if matches!(self.view, View::Preferences(_)) {
                "Personal preferences · This device".to_owned()
            } else {
                format!("Tasks · {}", terminal_text(&self.project))
            }),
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
                        if task["archived"] == true {
                            format!(
                                "{marker} [Archived] {}",
                                text(task, "title").replace('\n', " ")
                            )
                        } else {
                            format!(
                                "{marker} {}  {}",
                                text(task, "title").replace('\n', " "),
                                text(task, "saved_at")
                            )
                        }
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
                    "↑/↓ Choose  Enter Resume  n New  p Preferences
h Shared status  PgUp/PgDn Pages  r Refresh  Esc Exit",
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
                    if self.detail["archived"] == true {
                        "Archived · Read-only"
                    } else {
                        "Open"
                    }
                    .to_owned(),
                    match self.detail["sync_state"].as_str() {
                        Some("synced") => "Synced · Server confirmed this task",
                        Some("pending") => "Saved here · Pending sync",
                        Some("held") => "Held · Sharing paused",
                        _ => "Local only",
                    }
                    .to_owned(),
                    format!("Checkout · {}", text(&self.detail["checkout"], "state")),
                ];
                if self.detail["sync_state"] == "held"
                    && let Some(reason) = self.detail["publication"]["reason"].as_str()
                {
                    let explanation = match reason {
                        "server_regression" => "The server's saved history changed.",
                        "channel_purged" => "The destination channel was removed.",
                        "channel_archived" | "archived" => "The destination channel is archived.",
                        "stale_generation" => "The destination channel changed.",
                        "binding_disabled" => "The destination binding changed.",
                        "grant_revoked" | "membership_revoked" => {
                            "Access to the destination changed."
                        }
                        _ => reason,
                    };
                    lines.push(format!("Share held · {}", terminal_text(explanation)));
                }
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
                        let verification = &event["verification"];
                        if verification["revision"] == "moved" {
                            lines.push(
                                "Saved revision differs from the current checkout.".to_owned(),
                            );
                        }
                        for reference in verification["unavailable_references"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                        {
                            lines.push(format!("Missing reference · {}", terminal_text(reference)));
                        }
                    }
                }
                let controls = if self.detail["archived"] == true {
                    "↑/↓ Scroll  r Refresh  a Reopen  d Remove  Esc Tasks"
                } else if self.detail["publication"].is_null() {
                    "↑/↓ Scroll  r Refresh  s Share  a Archive  p Prefs  Esc Tasks"
                } else {
                    "↑/↓ Scroll  r Refresh  a Archive  p Preferences  Esc Tasks"
                };
                (lines.join("\n"), controls, self.scroll)
            }
            View::OpeningTask => (
                "Opening the task and checking the workspace.".to_owned(),
                "Esc Tasks",
                0,
            ),
            View::Sync => {
                let tasks = &self.shared_tasks;
                let selected = self.selected_shared;
                let mut lines = vec!["Shared task status".to_owned(), String::new()];
                if tasks.is_empty() {
                    lines.push("No shared tasks read in this workspace yet.".to_owned());
                    lines.push("Use memory shared in an approved agent session.".to_owned());
                }
                let start = selected.saturating_sub(2);
                for (index, task) in tasks.iter().enumerate().skip(start).take(4) {
                    let title = text(task, "title");
                    let label = if task["retired"] == true {
                        "Retired task".to_owned()
                    } else if title.is_empty() {
                        "Brief unavailable".to_owned()
                    } else {
                        title
                    };
                    lines.push(format!(
                        "{} {label}",
                        if index == selected { ">" } else { " " }
                    ));
                }
                if let Some(task) = tasks.get(selected) {
                    lines.push(String::new());
                    lines.push(format!("Task ID {}", text(task, "task_id")));
                    lines.push(format!(
                        "Last confirmed {}",
                        text(task, "last_confirmed_at")
                    ));
                    let pending = task["pending"].as_u64().unwrap_or_default();
                    if task["retired"] == true {
                        lines.push("Retired · Shared content removed".to_owned());
                    } else if pending > 0 {
                        lines.push(format!("Saved here · {pending} pending sync"));
                    } else if task["held"].is_null() {
                        lines.push("Synced as of the last confirmed read".to_owned());
                    }
                    if let Some(code) = task["held"].as_str() {
                        let reason = match code {
                            "stale_revision" => "A competing brief needs review.",
                            "stale_generation" => "The channel generation changed.",
                            "archived" | "channel_not_open" => "The channel or task is archived.",
                            "membership_revoked" | "grant_revoked" => "Sharing access was removed.",
                            "server_regression" => "The server has an older task history.",
                            "channel_purged" => "The remote channel was removed.",
                            "task_retired" | "content_unavailable" => {
                                "The shared task was retired."
                            }
                            _ => "This device could not send the update.",
                        };
                        lines.push(format!("Held · {reason}"));
                    }
                }
                (
                    lines.join("\n"),
                    "↑/↓ Choose  Enter Manage  r Refresh  Esc Tasks",
                    0,
                )
            }
            View::Cleanup => self.cleanup.as_ref().expect("cleanup panel").body(),
            View::Share(panel) => panel.body(rows[1].height.saturating_sub(2)),
            View::Preferences(panel) => {
                let (body, controls) = panel.body(rows[1].height.saturating_sub(2));
                (body, controls, 0)
            }
            View::Remove {
                preview,
                confirmation,
            } => {
                let details = format!(
                    "Remove this archived task?\n\n{}\n{} saved updates and {} brief edits\n\nExisting backups may still contain this task.\n\nType REMOVE to confirm: {}",
                    text(preview, "title"),
                    preview["event_count"].as_u64().unwrap_or(0),
                    preview["proposal_count"].as_u64().unwrap_or(0),
                    terminal_text(confirmation),
                );
                (details, "Enter Remove   Esc Cancel", 0)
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
        let notice = match &self.view {
            View::Preferences(panel) => &panel.notice,
            View::Share(panel) => &panel.notice,
            View::Cleanup => &self.cleanup.as_ref().expect("cleanup panel").notice,
            _ => &self.notice,
        };
        let footer = if notice.is_empty() {
            controls.to_owned()
        } else {
            format!("{}\n{controls}", terminal_text(notice))
        };
        frame.render_widget(Paragraph::new(footer), rows[2]);
    }
}

pub fn run(
    binding: String,
    project: String,
    preferences: bool,
) -> Result<terminal::RunOutcome, terminal::Error> {
    let mut panel = Panel::new(binding, project);
    if preferences {
        panel.open_preferences();
    } else {
        panel.refresh();
    }
    terminal::run(true, false, |screen| {
        loop {
            if let Some(signal) = terminal::take_signal() {
                return Ok(terminal::RunOutcome::Signal(signal));
            }
            if let View::Share(share) = &mut panel.view {
                share.poll();
            }
            panel.poll_task();
            if panel.cleanup.as_mut().is_some_and(CleanupPanel::poll)
                && matches!(panel.view, View::Sync)
            {
                panel.open_sync();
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
    fn a_late_task_read_keeps_the_selection_on_the_task_list() {
        let (sender, receiver) = mpsc::channel();
        let mut panel = Panel::new("binding".to_owned(), "Synthetic".to_owned());
        panel.tasks = vec![json!({"task_id":"a"}), json!({"task_id":"b"})];
        panel.selected = Some("a".to_owned());
        panel.reading = Some(TaskRead {
            task: "a".to_owned(),
            receiver,
        });
        panel.view = View::OpeningTask;

        assert!(panel.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(panel.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
        assert_eq!(panel.selected.as_deref(), Some("b"));
        sender
            .send(Ok(json!({"ok":true,"data":{"task_id":"a"}})))
            .unwrap();
        panel.poll_task();
        assert!(matches!(panel.view, View::Tasks));
        assert!(panel.detail.is_null());
        assert_eq!(panel.selected.as_deref(), Some("b"));
    }

    #[test]
    fn task_detail_explains_a_held_share_and_shows_refresh() {
        let mut terminal = Terminal::new(TestBackend::new(64, 20)).expect("terminal");
        let mut panel = Panel::new("binding".to_owned(), "Synthetic".to_owned());
        panel.view = View::Task;
        panel.detail = json!({
            "task_id": "task",
            "sync_state": "held",
            "publication": { "reason": "server_regression" },
        });
        terminal.draw(|frame| panel.draw(frame)).expect("draw");
        let screen = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains("The server's saved history changed."));
        assert!(screen.contains("r Refresh"));
    }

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
