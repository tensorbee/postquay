//! CLI routing. The offline sandbox preview is explicit; production commands
//! fail closed with a versioned JSON envelope and never open sample data.

use crate::domain::{self, Envelope, ErrorBody};
use crate::model::App;
use crate::service;
use crate::ui;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;

enum ServiceCommand {
    Start,
    Status,
    Stop,
}

enum ChannelCommand {
    Create { name: String, agent: String },
    Start(String),
    Stop(String),
}

enum Route {
    Demo,
    Help,
    AgentContext,
    AgentOther,
    Service(ServiceCommand),
    Channel(ChannelCommand),
    Bind {
        path: String,
        channel: String,
        agent: String,
    },
    Failure(ErrorBody),
}

pub fn run(args: Vec<String>) -> ExitCode {
    match route(&args) {
        Route::Demo => demo(),
        Route::Help => {
            print!("{}", help());
            ExitCode::SUCCESS
        }
        Route::AgentContext => agent_context(),
        Route::AgentOther => failure(ErrorBody::service_unavailable()),
        Route::Service(command) => service_command(command),
        Route::Channel(command) => channel_command(command),
        Route::Bind {
            path,
            channel,
            agent,
        } => bind_command(path, channel, agent),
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
        [first, rest @ ..] if first == "channel" => route_channel(rest),
        [first, rest @ ..] if first == "bind" => route_bind(rest),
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

fn route_channel(args: &[String]) -> Route {
    match args {
        [command, name, flag, agent] if command == "create" && flag == "--agent" => {
            Route::Channel(ChannelCommand::Create {
                name: name.clone(),
                agent: agent.clone(),
            })
        }
        [command, name] if command == "start" => {
            Route::Channel(ChannelCommand::Start(name.clone()))
        }
        [command, name] if command == "stop" => Route::Channel(ChannelCommand::Stop(name.clone())),
        [] => Route::Failure(ErrorBody::missing_command()),
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_bind(args: &[String]) -> Route {
    match args {
        [path, channel_flag, channel, agent_flag, agent]
            if channel_flag == "--channel" && agent_flag == "--agent" =>
        {
            Route::Bind {
                path: path.clone(),
                channel: channel.clone(),
                agent: agent.clone(),
            }
        }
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
        Some(operation) if operation == "context" => {
            if args.len() == 2 {
                Route::AgentContext
            } else {
                Route::Failure(ErrorBody::unsupported())
            }
        }
        Some(operation) if !domain::AGENT_OPERATIONS.contains(&operation.as_str()) => {
            Route::Failure(ErrorBody::unsupported())
        }
        Some(_) => Route::AgentOther,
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
        ServiceCommand::Status => service_result(service::status()),
        ServiceCommand::Stop => service_result(service::stop()),
    }
}

fn channel_command(command: ChannelCommand) -> ExitCode {
    match command {
        ChannelCommand::Create { name, agent } => {
            service_result(service::channel_create(&name, &agent))
        }
        ChannelCommand::Start(name) => service_result(service::channel_start(&name)),
        ChannelCommand::Stop(name) => service_result(service::channel_stop(&name)),
    }
}

fn bind_command(path: String, channel: String, agent: String) -> ExitCode {
    match absolute_path(&path) {
        Ok(path) => service_result(service::bind(&path, &channel, &agent)),
        Err(error) => failure(error),
    }
}

fn agent_context() -> ExitCode {
    match current_dir_string() {
        Ok(cwd) => service_result(service::context(&cwd)),
        Err(error) => failure(error),
    }
}

fn service_result(result: Result<serde_json::Value, service::ServiceError>) -> ExitCode {
    match result {
        Ok(value) => print_service_value(&value),
        Err(error) => service_failure(error),
    }
}

fn print_service_value(value: &serde_json::Value) -> ExitCode {
    println!("{value}");
    if value.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        return ExitCode::SUCCESS;
    }
    let code = value
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    ExitCode::from(match code {
        "missing_context" | "ambiguous_binding" => 3,
        "channel_stopped" | "binding_disabled" | "service_unavailable" => 4,
        _ => 2,
    })
}

fn absolute_path(path: &str) -> Result<String, ErrorBody> {
    let path = PathBuf::from(path);
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|_| invalid_path())?
            .join(path)
    };
    absolute
        .to_str()
        .map(str::to_owned)
        .ok_or_else(invalid_path)
}

fn current_dir_string() -> Result<String, ErrorBody> {
    std::env::current_dir()
        .map_err(|_| invalid_path())?
        .to_str()
        .map(str::to_owned)
        .ok_or_else(invalid_path)
}

fn invalid_path() -> ErrorBody {
    ErrorBody::new("invalid_path", false, "The workspace path is inaccessible.")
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
        service::ServiceError::Unavailable => ErrorBody::new(
            "service_unavailable",
            true,
            "The local service is not running.",
        ),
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
  postquay channel create NAME --agent AGENT
                                Create a local channel and its first agent.
  postquay channel start NAME   Mark a local channel running.
  postquay channel stop NAME    Mark a local channel stopped.
  postquay bind PATH --channel NAME --agent AGENT
                                Bind a workspace root to a channel and agent.
  postquay agent context --json Read the binding for the current directory.
  postquay agent <command> --json
                                Route a versioned request envelope to the local service.
  postquay --help, -h           Show this help.

Agent commands:
  context, inbox, thread, attachment, claim, renew, release,
  send, reply, resolve, receipt, wait

The foreground service is available on Unix only; Windows IPC is pending.
Only `context` is implemented; other agent commands fail closed until the agent API exists.
Only `postquay demo` opens sample data.
"
}
