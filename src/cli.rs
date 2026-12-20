//! CLI routing. The offline sandbox preview is explicit; production commands
//! fail closed with a versioned JSON envelope and never open sample data.

use crate::domain::{self, Envelope, ErrorBody};
use crate::model::App;
use crate::ui;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use std::io::{self, IsTerminal};
use std::process::ExitCode;

enum Route {
    Demo,
    Help,
    Agent,
    Failure(ErrorBody),
}

pub fn run(args: Vec<String>) -> ExitCode {
    match route(&args) {
        Route::Demo => demo(),
        Route::Help => {
            print!("{}", help());
            ExitCode::SUCCESS
        }
        Route::Agent => failure(ErrorBody::service_unavailable()),
        Route::Failure(error) => failure(error),
    }
}

fn route(args: &[String]) -> Route {
    match args {
        [] => Route::Failure(ErrorBody::missing_command()),
        [arg] if arg == "--help" || arg == "-h" => Route::Help,
        [arg] if arg == "demo" => Route::Demo,
        [first, rest @ ..] if first == "agent" => route_agent(rest),
        [_, ..] => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_agent(args: &[String]) -> Route {
    let json = args.iter().any(|arg| arg == "--json");
    let operation = args.iter().find(|arg| arg.as_str() != "--json");
    match operation {
        None => Route::Failure(ErrorBody::missing_command()),
        Some(_) if !json => Route::Failure(ErrorBody::json_required()),
        Some(operation) if !domain::AGENT_OPERATIONS.contains(&operation.as_str()) => {
            Route::Failure(ErrorBody::unsupported())
        }
        Some(_) => Route::Agent,
    }
}

fn failure(error: ErrorBody) -> ExitCode {
    let code = error.exit_code();
    let envelope = Envelope::failure(domain::request_id(), error);
    println!("{envelope}");
    ExitCode::from(code)
}

fn demo() -> ExitCode {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        eprintln!("Open the preview in an interactive terminal.");
        return ExitCode::FAILURE;
    }
    let mut app = App::default();
    let color = std::env::var_os("NO_COLOR").is_none();
    match ratatui::run(|terminal| -> io::Result<()> {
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
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn help() -> &'static str {
    "\
Postquay 0.1.0

Usage:
  postquay demo                 Open the offline sandbox preview.
  postquay agent <command> --json
                                Route a versioned request envelope to the local service.
  postquay --help, -h           Show this help.

Agent commands:
  context, inbox, thread, attachment, claim, renew, release,
  send, reply, resolve, receipt, wait

The local service, production TUI and live delivery are not available yet.
Agent commands return a structured service_unavailable error until the daemon exists.
Only `postquay demo` opens sample data.
"
}
