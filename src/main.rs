//! Offline interactive prototype. No service connections or filesystem writes.
mod coordinator;
mod model;
mod ui;
mod work;

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use model::App;
use std::io::{self, IsTerminal};

fn main() -> io::Result<()> {
    match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => {}
        [arg] if arg == "tui" => {}
        [arg] if arg == "--help" || arg == "-h" => {
            println!("postquay [tui]    Offline design preview. Q exits. No live commands.");
            return Ok(());
        }
        _ => {
            return Err(io::Error::other(
                "Preview only. No live commands available.",
            ));
        }
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "Open the preview in an interactive terminal.",
        ));
    }
    let mut app = App::default();
    let color = std::env::var_os("NO_COLOR").is_none();
    ratatui::run(|terminal| {
        loop {
            terminal.draw(|frame| ui::draw(frame, &app, color))?;
            if let Event::Key(k) = event::read()? {
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                if k.modifiers.contains(KeyModifiers::CONTROL) {
                    if k.code == KeyCode::Char('c') {
                        return Ok(());
                    }
                    continue;
                }
                if !app.handle(k.code) {
                    return Ok(());
                }
            }
        }
    })
}

#[cfg(test)]
mod tests;
