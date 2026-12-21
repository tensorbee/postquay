//! CLI routing. The offline sandbox preview is explicit; production commands
//! fail closed with a versioned JSON envelope and never open sample data.

use crate::domain::{self, Envelope, ErrorBody};
use crate::model::App;
use crate::service;
use crate::ui;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use std::io::{self, IsTerminal};
use std::process::ExitCode;

enum ServiceCommand {
    Start,
    Status,
    Stop,
}

enum Route {
    Demo,
    Help,
    Agent,
    Service(ServiceCommand),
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
        Route::Service(command) => service_command(command),
        Route::Failure(error) => failure(error),
    }
}

fn route(args: &[String]) -> Route {
    match args {
        [] => Route::Failure(ErrorBody::missing_command()),
        [arg] if arg == "--help" || arg == "-h" => Route::Help,
        [arg] if arg == "demo" => Route::Demo,
        [first, rest @ ..] if first == "agent" => route_agent(rest),
        [first, rest @ ..] if first == "service" => route_service(rest),
        [_, ..] => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_service(args: &[String]) -> Route {
    match args {
        [arg] if arg == "start" => Route::Service(ServiceCommand::Start),
        [arg] if arg == "status" => Route::Service(ServiceCommand::Status),
        [arg] if arg == "stop" => Route::Service(ServiceCommand::Stop),
        [] => Route::Failure(ErrorBody::missing_command()),
        _ => Route::Failure(ErrorBody::unsupported()),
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

fn service_command(command: ServiceCommand) -> ExitCode {
    match command {
        ServiceCommand::Start => match service::start() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => service_failure(error),
        },
        ServiceCommand::Status => match service::status() {
            Ok(value) => print_service_value(&value),
            Err(error) => service_failure(error),
        },
        ServiceCommand::Stop => match service::stop() {
            Ok(value) => print_service_value(&value),
            Err(error) => service_failure(error),
        },
    }
}

fn print_service_value(value: &serde_json::Value) -> ExitCode {
    println!("{value}");
    if value.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

fn service_failure(error: service::ServiceError) -> ExitCode {
    failure(service_error_body(error))
}

fn service_error_body(error: service::ServiceError) -> ErrorBody {
    match error {
        service::ServiceError::AlreadyRunning => ErrorBody::new(
            "service_already_running",
            false,
            "Another service owns this state directory.",
        ),
        service::ServiceError::UnsupportedPlatform => ErrorBody::new(
            "unsupported_platform",
            false,
            "Local service IPC is not supported on this platform yet.",
        ),
        service::ServiceError::InvalidStateDir(_) => ErrorBody::new(
            "invalid_state_directory",
            false,
            "The service state directory must be private, owned by the current user and not a symlink.",
        ),
        service::ServiceError::Journal(_) => {
            ErrorBody::new("journal_error", false, "The journal could not be opened.")
        }
        service::ServiceError::Io(_) => {
            ErrorBody::new("io_error", false, "Local service I/O failed.")
        }
        #[cfg(unix)]
        service::ServiceError::Protocol(_) => ErrorBody::new(
            "protocol_error",
            false,
            "The local service returned an invalid response.",
        ),
    }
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
  postquay service start        Run the foreground local service.
  postquay service status       Query the running service.
  postquay service stop         Stop the foreground service.
  postquay agent <command> --json
                                Route a versioned request envelope to the local service.
  postquay --help, -h           Show this help.

Agent commands:
  context, inbox, thread, attachment, claim, renew, release,
  send, reply, resolve, receipt, wait

The foreground service is available on Unix only; Windows IPC is pending.
Agent commands return a structured service_unavailable error until the agent API exists.
Only `postquay demo` opens sample data.
"
}
