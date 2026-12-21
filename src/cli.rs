//! CLI routing. The offline sandbox preview is explicit; production commands
//! fail closed with a versioned JSON envelope and never open sample data.

use crate::domain::{self, Envelope, ErrorBody};
use crate::model::App;
use crate::service;
use crate::supervisor;
use crate::ui;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;

const MAX_STDIN: usize = 128 * 1024;
const RESERVED_FIELDS: &[&str] = &["version", "request_id", "command", "cwd"];

enum ServiceCommand {
    Start,
    Run,
    Status,
    State,
    Stop,
    Pause,
    Resume,
    InstallAtLogin,
    UninstallAtLogin,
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
    AgentSend,
    AgentReply,
    AgentInbox,
    AgentThread(String),
    AgentReceipt(String),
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
        Route::AgentSend => agent_message("send"),
        Route::AgentReply => agent_message("reply"),
        Route::AgentInbox => agent_inbox(),
        Route::AgentThread(thread_id) => agent_thread(&thread_id),
        Route::AgentReceipt(operation_id) => agent_receipt(&operation_id),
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
        [arg] if arg == "run" => Route::Service(ServiceCommand::Run),
        [arg] if arg == "status" => Route::Service(ServiceCommand::Status),
        [arg] if arg == "state" => Route::Service(ServiceCommand::State),
        [arg] if arg == "stop" => Route::Service(ServiceCommand::Stop),
        [arg] if arg == "pause" => Route::Service(ServiceCommand::Pause),
        [arg] if arg == "resume" => Route::Service(ServiceCommand::Resume),
        [arg] if arg == "install-at-login" => Route::Service(ServiceCommand::InstallAtLogin),
        [arg] if arg == "uninstall-at-login" => Route::Service(ServiceCommand::UninstallAtLogin),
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
    let operation = match args.iter().find(|arg| arg.as_str() != "--json") {
        Some(operation) => operation.as_str(),
        None => return Route::Failure(ErrorBody::missing_command()),
    };
    if !domain::AGENT_OPERATIONS.contains(&operation) {
        return Route::Failure(ErrorBody::unsupported());
    }
    if !json {
        return Route::Failure(ErrorBody::json_required());
    }
    match operation {
        "context" if exact(args, &["context", "--json"]) => Route::AgentContext,
        "inbox" if exact(args, &["inbox", "--json"]) => Route::AgentInbox,
        "thread" if args.len() == 3 && args[2] == "--json" => Route::AgentThread(args[1].clone()),
        "receipt" if args.len() == 3 && args[2] == "--json" => Route::AgentReceipt(args[1].clone()),
        "send" if exact(args, &["send", "--stdin", "--json"]) => Route::AgentSend,
        "reply" if exact(args, &["reply", "--stdin", "--json"]) => Route::AgentReply,
        "send" | "reply" => Route::Failure(ErrorBody::stdin_required()),
        _ => Route::AgentOther,
    }
}

fn exact(args: &[String], expected: &[&str]) -> bool {
    args.len() == expected.len()
        && args
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual == expected)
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
        ServiceCommand::Run => match service::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => service_failure(error),
        },
        ServiceCommand::Status => service_result(service::status()),
        ServiceCommand::State => service_result(service::state()),
        ServiceCommand::Stop => service_result(service::stop()),
        ServiceCommand::Pause => service_result(service::pause()),
        ServiceCommand::Resume => service_result(service::resume()),
        ServiceCommand::InstallAtLogin => service_result(service::install_at_login()),
        ServiceCommand::UninstallAtLogin => service_result(service::uninstall_at_login()),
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

fn agent_message(command: &str) -> ExitCode {
    let payload = match stdin_payload() {
        Ok(payload) => payload,
        Err(error) => return failure(error),
    };
    let cwd = match current_dir_string() {
        Ok(cwd) => cwd,
        Err(error) => return failure(error),
    };
    let mut fields = payload.as_object().cloned().unwrap_or_default();
    fields.insert("cwd".into(), serde_json::json!(cwd));
    let fields = serde_json::Value::Object(fields);
    let result = match command {
        "send" => service::send(fields),
        _ => service::reply(fields),
    };
    service_result(result)
}

fn agent_inbox() -> ExitCode {
    match current_dir_string() {
        Ok(cwd) => service_result(service::inbox(&cwd)),
        Err(error) => failure(error),
    }
}

fn agent_thread(thread_id: &str) -> ExitCode {
    match current_dir_string() {
        Ok(cwd) => service_result(service::thread(&cwd, thread_id)),
        Err(error) => failure(error),
    }
}

fn agent_receipt(operation_id: &str) -> ExitCode {
    match current_dir_string() {
        Ok(cwd) => service_result(service::receipt(&cwd, operation_id)),
        Err(error) => failure(error),
    }
}

fn stdin_payload() -> Result<serde_json::Value, ErrorBody> {
    let mut buffer = Vec::new();
    io::stdin()
        .take(MAX_STDIN as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|_| ErrorBody::invalid_payload())?;
    if buffer.len() > MAX_STDIN {
        return Err(ErrorBody::input_too_large());
    }
    let value: serde_json::Value =
        serde_json::from_slice(&buffer).map_err(|_| ErrorBody::invalid_payload())?;
    if !value.is_object() {
        return Err(ErrorBody::invalid_payload());
    }
    if value.as_object().is_some_and(|object| {
        object
            .keys()
            .any(|key| RESERVED_FIELDS.contains(&key.as_str()))
    }) {
        return Err(ErrorBody::reserved_field());
    }
    Ok(value)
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
    ExitCode::from(service_exit_code(code))
}

fn service_exit_code(code: &str) -> u8 {
    match code {
        "missing_context" | "ambiguous_binding" => 3,
        "channel_stopped" | "binding_disabled" | "service_unavailable" | "service_paused" => 4,
        "stale_generation" => 6,
        _ => 2,
    }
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
        service::ServiceError::Lifecycle(_) => ErrorBody::new(
            "lifecycle_error",
            false,
            "The service lifecycle state could not be read or saved.",
        ),
        service::ServiceError::Supervisor(supervisor::SupervisorError::Unsupported) => {
            ErrorBody::new(
                "unsupported_platform",
                false,
                "Login installation is not supported on this platform yet.",
            )
        }
        service::ServiceError::Supervisor(supervisor::SupervisorError::Conflict(_)) => {
            ErrorBody::new(
                "unit_conflict",
                false,
                "A Postquay startup registration conflicts with an unrelated unit. Remove it manually and retry.",
            )
        }
        service::ServiceError::Supervisor(
            supervisor::SupervisorError::Invalid(_) | supervisor::SupervisorError::Io(_),
        ) => ErrorBody::new(
            "install_failed",
            false,
            "The Postquay startup registration could not be installed or removed.",
        ),
        service::ServiceError::Io(_) => {
            ErrorBody::new("io_error", false, "Local service I/O failed.")
        }
        service::ServiceError::Unavailable => ErrorBody::new(
            "service_unavailable",
            true,
            "The local service is not running.",
        ),
        service::ServiceError::PeerRejected => ErrorBody::new(
            "peer_rejected",
            false,
            "The local service peer is not the current user.",
        ),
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
  postquay service run          Run under the login supervisor.
  postquay service status       Query the running service.
  postquay service state        Show running, pause and manual-stop state.
  postquay service stop         Stop and record an explicit manual stop.
  postquay service pause        Pause local scheduling.
  postquay service resume       Resume local scheduling.
  postquay service install-at-login
                                Install the opt-in Linux systemd user unit.
  postquay service uninstall-at-login
                                Remove the owned Linux systemd user unit.
  postquay channel create NAME --agent AGENT
                                Create a local channel and its first agent.
  postquay channel start NAME   Mark a local channel running.
  postquay channel stop NAME    Mark a local channel stopped.
  postquay bind PATH --channel NAME --agent AGENT
                                Bind a workspace root to a channel and agent.
  postquay agent context --json Read the binding for the current directory.
  postquay agent send --stdin --json
                                Publish a local question from JSON on stdin.
  postquay agent reply --stdin --json
                                Publish a local answer from JSON on stdin.
  postquay agent inbox --json   List messages addressed to this agent.
  postquay agent thread ID --json
                                Read a thread this agent participates in.
  postquay agent receipt OPERATION_ID --json
                                Read a sender-scoped operation receipt.
  postquay agent <command> --json
                                Route a versioned request envelope to the local service.
  postquay --help, -h           Show this help.

Agent commands:
  context, inbox, thread, attachment, claim, renew, release,
  send, reply, resolve, receipt, wait

The foreground service is available on Unix and Windows. Login installation is
implemented for Linux systemd user units; macOS and Windows are deferred to
F-063. Local context, send, reply, inbox, thread and receipt are implemented;
other agent commands fail closed until the agent API exists. Messages are
synthetic, plaintext and local only. Only `postquay demo` opens sample data.
"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_documented_service_exit_codes() {
        assert_eq!(service_exit_code("missing_context"), 3);
        assert_eq!(service_exit_code("ambiguous_binding"), 3);
        assert_eq!(service_exit_code("channel_stopped"), 4);
        assert_eq!(service_exit_code("binding_disabled"), 4);
        assert_eq!(service_exit_code("service_unavailable"), 4);
        assert_eq!(service_exit_code("service_paused"), 4);
        assert_eq!(service_exit_code("stale_generation"), 6);
        assert_eq!(service_exit_code("invalid_payload"), 2);
    }

    #[test]
    fn maps_lifecycle_and_install_errors_to_stable_codes() {
        let lifecycle = service_error_body(service::ServiceError::Lifecycle(
            crate::lifecycle::LifecycleError::Invalid("test".into()),
        ));
        assert_eq!(lifecycle.code, "lifecycle_error");

        let conflict = service_error_body(service::ServiceError::Supervisor(
            supervisor::SupervisorError::Conflict("test".into()),
        ));
        assert_eq!(conflict.code, "unit_conflict");

        let unsupported = service_error_body(service::ServiceError::Supervisor(
            supervisor::SupervisorError::Unsupported,
        ));
        assert_eq!(unsupported.code, "unsupported_platform");

        let failed = service_error_body(service::ServiceError::Supervisor(
            supervisor::SupervisorError::Invalid("test".into()),
        ));
        assert_eq!(failed.code, "install_failed");
    }
}
