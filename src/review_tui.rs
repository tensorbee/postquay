//! The local operator's review queue and selected-pass preview.
use crate::{review::queue, service, task_tui, terminal};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    widgets::{Block, Paragraph, Wrap},
};
use serde_json::{Value, json};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

enum Read {
    Page(Option<String>),
    Pass { review_id: Value, pass: Value },
}

impl Read {
    fn call(&self, binding: &str) -> Result<Value, service::ServiceError> {
        match self {
            Self::Page(after) => {
                service::task_operator("review_operator_list", binding, json!({"after": after}))
            }
            Self::Pass { review_id, pass } => service::task_operator(
                "review_operator_show",
                binding,
                json!({"review_id": review_id, "pass": pass}),
            ),
        }
    }
}

#[derive(Default)]
struct Panel {
    binding: String,
    channel: String,
    reviews: Vec<Value>,
    picked: usize,
    after: Option<String>,
    next: Option<String>,
    detail: Option<String>,
    scroll: u16,
    notice: String,
    reading: Option<Receiver<(Read, Result<Value, service::ServiceError>)>>,
}

impl Panel {
    fn request(&mut self, read: Read) {
        if self.reading.is_some() {
            return;
        }
        let binding = self.binding.clone();
        let (send, receive) = mpsc::channel();
        match std::thread::Builder::new()
            .name("review-panel-read".into())
            .spawn(move || {
                let reply = read.call(&binding);
                let _ = send.send((read, reply));
            }) {
            Ok(_) => {
                self.reading = Some(receive);
                self.notice = "Reading reviews…".into();
            }
            Err(_) => self.notice = "Could not start the review read. Press r to retry.".into(),
        }
    }

    fn read_ready(&mut self) {
        let Some(waiting) = &self.reading else { return };
        let response = waiting.try_recv();
        if matches!(response, Err(TryRecvError::Empty)) {
            return;
        }
        self.reading = None;
        match response {
            Ok((read, Ok(reply))) if reply["ok"] == true => {
                self.notice.clear();
                let data = &reply["data"];
                match read {
                    Read::Page(after) => self.show_page(after, data),
                    Read::Pass { review_id, pass } => {
                        if self
                            .reviews
                            .get(self.picked)
                            .is_some_and(|row| row["review_id"] == review_id && row["pass"] == pass)
                        {
                            self.detail = Some(task_tui::terminal_text(&queue::markdown(data)));
                            self.scroll = 0;
                        }
                    }
                }
            }
            Ok((_, Ok(reply))) => self.notice = task_tui::text(&reply["error"], "description"),
            _ => self.notice = "The local service could not answer. Press r to retry.".into(),
        }
    }

    fn refresh(&mut self) {
        self.load_page(self.after.clone());
    }

    fn load_page(&mut self, after: Option<String>) {
        self.request(Read::Page(after));
    }

    fn show_page(&mut self, after: Option<String>, page: &Value) {
        let previous = if self.after == after {
            self.reviews
                .get(self.picked)
                .map(|row| row["review_id"].clone())
        } else {
            self.picked = 0;
            None
        };
        self.after = after;
        self.reviews = page["reviews"].as_array().cloned().unwrap_or_default();
        self.next = page["next_after"].as_str().map(str::to_owned);
        self.picked = previous
            .and_then(|id| self.reviews.iter().position(|item| item["review_id"] == id))
            .unwrap_or_else(|| self.picked.min(self.reviews.len().saturating_sub(1)));
    }

    fn open(&mut self) {
        let Some(review) = self.reviews.get(self.picked) else {
            return;
        };
        self.request(Read::Pass {
            review_id: review["review_id"].clone(),
            pass: review["pass"].clone(),
        });
    }

    fn draw(&self, frame: &mut Frame<'_>) {
        let [body, footer] =
            Layout::vertical([Constraint::Min(2), Constraint::Length(3)]).areas(frame.area());
        let title = format!(" Reviews · {} ", self.channel);
        if let Some(detail) = &self.detail {
            frame.render_widget(
                Paragraph::new(detail.as_str())
                    .block(Block::bordered().title(title))
                    .scroll((self.scroll, 0))
                    .wrap(Wrap { trim: false }),
                body,
            );
        } else {
            let start = self
                .picked
                .saturating_sub(usize::from(body.height.saturating_sub(4)));
            let rows = self
                .reviews
                .iter()
                .enumerate()
                .skip(start)
                .map(|(index, review)| {
                    let selected = if index == self.picked { ">" } else { " " };
                    let revision = task_tui::text(review, "head");
                    let revision = revision.get(..12).unwrap_or(&revision);
                    format!(
                        "{selected} {} · {} · pass {}",
                        queue::label(review["status"].as_str().unwrap_or_default()),
                        revision,
                        review["pass"]
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let rows = if rows.is_empty() {
                if self.reading.is_some() {
                    String::new()
                } else {
                    "No reviews for this binding.".to_owned()
                }
            } else {
                rows
            };
            frame.render_widget(
                Paragraph::new(rows).block(Block::bordered().title(title)),
                body,
            );
        }
        let commands = if self.detail.is_some() {
            "↑↓ Scroll · Esc Back · q Quit"
        } else {
            "↑↓ Select · Enter Open · r Refresh · n Next · Home First · q Quit"
        };
        frame.render_widget(
            Paragraph::new(format!("{commands}\n{}", self.notice)).wrap(Wrap { trim: false }),
            footer,
        );
    }

    fn key(&mut self, key: KeyCode) -> bool {
        match (self.detail.is_some(), key) {
            (_, KeyCode::Char('q')) | (false, KeyCode::Esc) => return false,
            (true, KeyCode::Esc) => self.detail = None,
            (true, KeyCode::Up) => self.scroll = self.scroll.saturating_sub(1),
            (true, KeyCode::Down) => self.scroll = self.scroll.saturating_add(1),
            (false, KeyCode::Up) => self.picked = self.picked.saturating_sub(1),
            (false, KeyCode::Down) => {
                self.picked = (self.picked + 1).min(self.reviews.len().saturating_sub(1))
            }
            (false, KeyCode::Enter) => self.open(),
            (false, KeyCode::Char('r')) => self.refresh(),
            (false, KeyCode::Char('n')) if self.next.is_some() => self.load_page(self.next.clone()),
            (false, KeyCode::Home) => self.load_page(None),
            _ => {}
        }
        true
    }
}

pub fn run(binding: String, channel: String) -> Result<terminal::RunOutcome, terminal::Error> {
    let mut panel = Panel {
        binding,
        channel,
        ..Panel::default()
    };
    panel.refresh();
    terminal::run(true, false, |screen| {
        loop {
            if let Some(signal) = terminal::take_signal() {
                return Ok(terminal::RunOutcome::Signal(signal));
            }
            panel.read_ready();
            screen.draw(|frame| panel.draw(frame))?;
            if event::poll(Duration::from_millis(200))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
                && !panel.key(key.code)
            {
                return Ok(terminal::RunOutcome::Quit);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unanswered_read_leaves_navigation_and_quit_available() {
        let (_waiting, receiver) = mpsc::channel();
        let mut panel = Panel {
            reviews: vec![json!({"review_id":"a"}), json!({"review_id":"b"})],
            reading: Some(receiver),
            ..Panel::default()
        };
        panel.read_ready();
        assert!(panel.key(KeyCode::Down));
        assert_eq!(panel.picked, 1);
        assert!(!panel.key(KeyCode::Char('q')));
    }

    #[test]
    fn a_page_error_keeps_the_last_successful_cursor() {
        let (reply, receiver) = mpsc::channel();
        let mut panel = Panel {
            after: Some("first".into()),
            next: Some("next".into()),
            reading: Some(receiver),
            ..Panel::default()
        };
        reply
            .send((
                Read::Page(Some("next".into())),
                Ok(json!({
                    "ok":false, "error":{"description":"Try again."}
                })),
            ))
            .unwrap();
        panel.read_ready();
        assert_eq!(panel.after.as_deref(), Some("first"));
        assert_eq!(panel.next.as_deref(), Some("next"));
        assert_eq!(panel.notice, "Try again.");
    }
}
