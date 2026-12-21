//! CLI routing. The offline sandbox preview is explicit; production commands
//! fail closed with a versioned JSON envelope and never open sample data.

use crate::client::{self, ClientError};
use crate::domain::{self, Envelope, ErrorBody};
use crate::model::App;
use crate::service;
use crate::session::{self, HandleError};
use crate::supervisor;
use crate::ui;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde_json::{Map, Value, json};
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use uuid::Uuid;

const MAX_STDIN: usize = 128 * 1024;
const RESERVED_FIELDS: &[&str] = &[
    "version",
    "request_id",
    "command",
    "cwd",
    "session",
    "agent",
    "channel",
    "binding",
    "sender",
    "from",
];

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
    Tui,
    Help,
    AgentContext,
    AgentSend,
    AgentReply,
    AgentInbox,
    AgentThread(String),
    AgentReceipt(String),
    AgentOther,
    Service(ServiceCommand),
    Serve(String),
    Channel(ChannelCommand),
    Bind {
        path: String,
        channel: String,
        agent: String,
    },
    SessionLaunch {
        binding: String,
        ttl_seconds: u64,
        program: String,
        args: Vec<String>,
    },
    SessionRevoke(String),
    Login(LoginOptions),
    ProfileLogout(String),
    Failure(ErrorBody),
}

struct LoginOptions {
    profile: String,
    origin: String,
    organisation_id: Option<String>,
    device_code: bool,
    yes: bool,
}

pub fn run(args: Vec<String>) -> ExitCode {
    let session = session::read_handle();
    match route(&args, session.is_some()) {
        Route::Demo => demo(),
        Route::Tui => tui(),
        Route::Help => {
            print!("{}", help());
            ExitCode::SUCCESS
        }
        Route::AgentContext => agent_context(session.as_deref()),
        Route::AgentSend => agent_message(session.as_deref(), "send"),
        Route::AgentReply => agent_message(session.as_deref(), "reply"),
        Route::AgentInbox => agent_inbox(session.as_deref()),
        Route::AgentThread(thread_id) => agent_thread(session.as_deref(), &thread_id),
        Route::AgentReceipt(operation_id) => agent_receipt(session.as_deref(), &operation_id),
        Route::AgentOther => failure(ErrorBody::service_unavailable()),
        Route::Service(command) => service_command(command),
        Route::Serve(config) => crate::server::serve(&config),
        Route::Channel(command) => channel_command(command),
        Route::Bind {
            path,
            channel,
            agent,
        } => bind_command(path, channel, agent),
        Route::SessionLaunch {
            binding,
            ttl_seconds,
            program,
            args,
        } => session_launch(binding, ttl_seconds, program, args),
        Route::SessionRevoke(session_id) => session_revoke(&session_id),
        Route::Login(options) => login(options),
        Route::ProfileLogout(profile) => profile_logout(profile),
        Route::Failure(error) => failure(error),
    }
}

fn route(args: &[String], has_session: bool) -> Route {
    match args {
        [] => Route::Failure(ErrorBody::missing_command()),
        [arg] if arg == "--help" || arg == "-h" => Route::Help,
        [first, ..]
            if has_session
                && matches!(
                    first.as_str(),
                    "demo"
                        | "tui"
                        | "service"
                        | "serve"
                        | "channel"
                        | "bind"
                        | "session"
                        | "login"
                        | "profile"
                ) =>
        {
            Route::Failure(ErrorBody::operator_forbidden())
        }
        [arg] if arg == "demo" => Route::Demo,
        [arg] if arg == "tui" => Route::Tui,
        [first, rest @ ..] if first == "agent" => route_agent(rest),
        [first, rest @ ..] if first == "service" => route_service(rest),
        [first, rest @ ..] if first == "serve" => route_serve(rest),
        [first, rest @ ..] if first == "channel" => route_channel(rest),
        [first, rest @ ..] if first == "bind" => route_bind(rest),
        [first, rest @ ..] if first == "session" => route_session(rest),
        [first, rest @ ..] if first == "login" => route_login(rest),
        [first, rest @ ..] if first == "profile" => route_profile(rest),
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

fn route_serve(args: &[String]) -> Route {
    match args {
        [flag, path] if flag == "--config" => Route::Serve(path.clone()),
        [] => Route::Failure(ErrorBody::missing_config()),
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_login(args: &[String]) -> Route {
    let mut profile: Option<String> = None;
    let mut origin: Option<String> = None;
    let mut organisation: Option<String> = None;
    let mut device_code = false;
    let mut yes = false;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--profile" => {
                if profile.is_some() {
                    return Route::Failure(ClientError::InvalidLoginArgs.to_error_body());
                }
                match args.get(index + 1) {
                    Some(value) => profile = Some(value.clone()),
                    None => return Route::Failure(ClientError::InvalidLoginArgs.to_error_body()),
                }
                index += 2;
            }
            "--origin" => {
                if origin.is_some() {
                    return Route::Failure(ClientError::InvalidLoginArgs.to_error_body());
                }
                match args.get(index + 1) {
                    Some(value) => origin = Some(value.clone()),
                    None => return Route::Failure(ClientError::InvalidLoginArgs.to_error_body()),
                }
                index += 2;
            }
            "--organisation" => {
                if organisation.is_some() {
                    return Route::Failure(ClientError::InvalidLoginArgs.to_error_body());
                }
                match args.get(index + 1) {
                    Some(value) => organisation = Some(value.clone()),
                    None => return Route::Failure(ClientError::InvalidLoginArgs.to_error_body()),
                }
                index += 2;
            }
            "--device-code" => {
                if device_code {
                    return Route::Failure(ClientError::InvalidLoginArgs.to_error_body());
                }
                device_code = true;
                index += 1;
            }
            "--yes" => {
                if yes {
                    return Route::Failure(ClientError::InvalidLoginArgs.to_error_body());
                }
                yes = true;
                index += 1;
            }
            _ => return Route::Failure(ClientError::InvalidLoginArgs.to_error_body()),
        }
    }

    match (profile, origin) {
        (Some(profile), Some(origin)) => Route::Login(LoginOptions {
            profile,
            origin,
            organisation_id: organisation,
            device_code,
            yes,
        }),
        _ => Route::Failure(ClientError::InvalidLoginArgs.to_error_body()),
    }
}

fn route_profile(args: &[String]) -> Route {
    match args {
        [command, flag, profile] if command == "logout" && flag == "--profile" => {
            Route::ProfileLogout(profile.clone())
        }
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

fn route_session(args: &[String]) -> Route {
    match args {
        [command, rest @ ..] if command == "launch" => parse_launch(rest),
        [command, session_id] if command == "revoke" => Route::SessionRevoke(session_id.clone()),
        [] => Route::Failure(ErrorBody::missing_command()),
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn parse_launch(args: &[String]) -> Route {
    let Some(separator) = args.iter().position(|arg| arg == "--") else {
        return Route::Failure(ErrorBody::invalid_session_launch());
    };
    let options = &args[..separator];
    let program_args = &args[separator + 1..];
    if program_args.is_empty() {
        return Route::Failure(ErrorBody::invalid_session_launch());
    }

    let mut binding = None;
    let mut ttl_seconds = session::DEFAULT_TTL_SECONDS;
    let mut index = 0;
    while index < options.len() {
        match options[index].as_str() {
            "--binding" => {
                let Some(value) = options.get(index + 1) else {
                    return Route::Failure(ErrorBody::invalid_session_launch());
                };
                binding = Some(value.clone());
                index += 2;
            }
            "--ttl" => {
                let Some(value) = options.get(index + 1) else {
                    return Route::Failure(ErrorBody::invalid_session_launch());
                };
                let Ok(seconds) = value.parse::<u64>() else {
                    return Route::Failure(ErrorBody::invalid_ttl());
                };
                if !(session::MIN_TTL_SECONDS..=session::MAX_TTL_SECONDS).contains(&seconds) {
                    return Route::Failure(ErrorBody::invalid_ttl());
                }
                ttl_seconds = seconds;
                index += 2;
            }
            _ => return Route::Failure(ErrorBody::invalid_session_launch()),
        }
    }

    let Some(binding) = binding else {
        return Route::Failure(ErrorBody::invalid_session_launch());
    };
    if Uuid::parse_str(&binding).is_err() {
        return Route::Failure(ErrorBody::invalid_binding());
    }
    Route::SessionLaunch {
        binding,
        ttl_seconds,
        program: program_args[0].clone(),
        args: program_args[1..].to_vec(),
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

fn agent_context(session: Option<&str>) -> ExitCode {
    let Some(session) = session else {
        return failure(ErrorBody::session_required());
    };
    service_result(service::context(session))
}

fn agent_message(session: Option<&str>, command: &str) -> ExitCode {
    let payload = match stdin_payload() {
        Ok(payload) => payload,
        Err(error) => return failure(error),
    };
    let Some(session) = session else {
        return failure(ErrorBody::session_required());
    };
    let mut fields = payload.as_object().cloned().unwrap_or_default();
    fields.insert("session".into(), serde_json::json!(session));
    let fields = serde_json::Value::Object(fields);
    let result = match command {
        "send" => service::send(fields),
        _ => service::reply(fields),
    };
    service_result(result)
}

fn agent_inbox(session: Option<&str>) -> ExitCode {
    let Some(session) = session else {
        return failure(ErrorBody::session_required());
    };
    service_result(service::inbox(session))
}

fn agent_thread(session: Option<&str>, thread_id: &str) -> ExitCode {
    let Some(session) = session else {
        return failure(ErrorBody::session_required());
    };
    service_result(service::thread(session, thread_id))
}

fn agent_receipt(session: Option<&str>, operation_id: &str) -> ExitCode {
    let Some(session) = session else {
        return failure(ErrorBody::session_required());
    };
    service_result(service::receipt(session, operation_id))
}

fn session_launch(
    binding: String,
    ttl_seconds: u64,
    program: String,
    args: Vec<String>,
) -> ExitCode {
    if !cfg!(target_os = "linux") {
        return failure(ErrorBody::unsupported_platform());
    }
    let value = match service::session_launch(&binding, ttl_seconds) {
        Ok(value) => value,
        Err(error) => return service_failure(error),
    };
    if value.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        return print_service_value(&value);
    }
    let Some(data) = value.get("data").and_then(serde_json::Value::as_object) else {
        return failure(ErrorBody::session_launch_failed());
    };
    let Some(capability) = data.get("capability").and_then(serde_json::Value::as_str) else {
        return failure(ErrorBody::session_launch_failed());
    };
    let Some(session_id) = data.get("session_id").and_then(serde_json::Value::as_str) else {
        return failure(ErrorBody::session_launch_failed());
    };
    let Some(root) = data.get("root").and_then(serde_json::Value::as_str) else {
        return failure(ErrorBody::session_launch_failed());
    };
    let info = serde_json::json!({
        "session_id": session_id,
        "instance_id": data.get("instance_id").cloned().unwrap_or(serde_json::Value::Null),
        "binding_id": data.get("binding_id").cloned().unwrap_or(serde_json::Value::Null),
        "channel": data.get("channel").cloned().unwrap_or(serde_json::Value::Null),
        "agent": data.get("agent").cloned().unwrap_or(serde_json::Value::Null),
        "expires_in_seconds": data.get("expires_in_seconds").cloned().unwrap_or(serde_json::Value::Null),
    });
    eprintln!("{info}");

    let mut child = match session::spawn(&program, &args, capability, root) {
        Ok(child) => child,
        Err(error) => {
            let _ = service::session_revoke(session_id);
            return match error {
                HandleError::Unsupported => failure(ErrorBody::unsupported_platform()),
                HandleError::Io(_) => failure(ErrorBody::session_launch_failed()),
            };
        }
    };
    let status = child.wait();
    let _ = service::session_revoke(session_id);
    match status {
        Ok(status) => ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8),
        Err(_) => failure(ErrorBody::session_launch_failed()),
    }
}

fn session_revoke(session_id: &str) -> ExitCode {
    if !cfg!(target_os = "linux") {
        return failure(ErrorBody::unsupported_platform());
    }
    service_result(service::session_revoke(session_id))
}

fn login(options: LoginOptions) -> ExitCode {
    if !client::validate_profile_name(&options.profile) {
        return failure(ClientError::InvalidProfile.to_error_body());
    }
    let origin = match client::validate_origin(&options.origin) {
        Ok(origin) => origin,
        Err(error) => return failure(error.to_error_body()),
    };
    let organisation_id = match options.organisation_id.as_deref() {
        None => None,
        Some(value) => match Uuid::parse_str(value) {
            Ok(uuid) => Some(uuid.to_string()),
            Err(_) => return failure(ClientError::InvalidLoginArgs.to_error_body()),
        },
    };

    // Preflight: the profile name and origin are valid and the OS credential
    // store is usable. A locked or missing store fails before any browser flow.
    let preflight = match service::login_preflight(&options.profile, &origin) {
        Ok(value) => value,
        Err(error) => return service_failure(error),
    };
    if preflight.get("ok").and_then(Value::as_bool) != Some(true) {
        return print_service_value(&preflight);
    }
    // A signed-out profile at the same origin offers its previous device id so
    // the server can reuse the device row. A different origin never supplies it.
    let previous_device_id = preflight
        .get("data")
        .and_then(|data| data.get("device_id"))
        .and_then(Value::as_str)
        .filter(|value| Uuid::parse_str(value).is_ok())
        .map(str::to_owned);

    let config = match client::http::fetch_auth_config(&origin) {
        Ok(config) => config,
        Err(error) => return failure(error.to_error_body()),
    };
    let issuer = match client::validate_issuer(&config.issuer) {
        Ok(issuer) => issuer,
        Err(error) => return failure(error.to_error_body()),
    };
    let discovery = match client::oidc::discover(&issuer) {
        Ok(discovery) => discovery,
        Err(error) => return failure(error.to_error_body()),
    };

    let (id_token, flow, nonce) = if options.device_code {
        if !config.device_code {
            return failure(ClientError::UnsupportedDeviceCode.to_error_body());
        }
        let grant = match client::oidc::start_device(&discovery, &config) {
            Ok(grant) => grant,
            Err(error) => return failure(error.to_error_body()),
        };
        let id_token = match client::oidc::poll_device(&discovery, &config, &grant, |grant| {
            eprintln!(
                "Open {} and enter the code {}.",
                grant.verification_uri, grant.user_code
            );
            if let Some(complete) = &grant.verification_uri_complete {
                eprintln!("Or open {complete} to approve this device.");
            }
        }) {
            Ok(token) => token,
            Err(error) => return failure(error.to_error_body()),
        };
        (id_token, "device", None)
    } else {
        let browser = match client::oidc::BrowserFlow::start(&discovery, &config) {
            Ok(browser) => browser,
            Err(error) => return failure(error.to_error_body()),
        };
        if let Err(error) = browser.open() {
            return failure(error.to_error_body());
        }
        let code = match browser.wait_for_code() {
            Ok(code) => code,
            Err(error) => return failure(error.to_error_body()),
        };
        let id_token = match browser.finish(&discovery, &config, &code) {
            Ok(token) => token,
            Err(error) => return failure(error.to_error_body()),
        };
        // Keep the transient nonce copy zeroized on drop.
        let nonce = Some(browser.nonce.clone());
        (id_token, "browser", nonce)
    };

    let mut body = Map::new();
    body.insert("id_token".into(), json!(id_token.as_str()));
    body.insert("flow".into(), json!(flow));
    if let Some(nonce) = &nonce {
        body.insert("nonce".into(), json!(nonce.as_str()));
    }
    if let Some(organisation_id) = &organisation_id {
        body.insert("organisation_id".into(), json!(organisation_id));
    }
    let mut device = Map::new();
    device.insert("hostname_label".into(), json!(client::suggested_hostname()));
    device.insert("platform".into(), json!(client::platform()));
    if let Some(device_id) = &previous_device_id {
        device.insert("device_id".into(), json!(device_id));
    }
    body.insert("device".into(), Value::Object(device));

    let response = match client::http::exchange(&origin, &Value::Object(body)) {
        Ok(response) => response,
        Err(error) => return failure(error.to_error_body()),
    };
    if response.status != 200 {
        return failure(auth_server_error(&response.body));
    }
    let credentials = match client::http::parse_credentials(&response.body) {
        Ok(credentials) => credentials,
        Err(error) => return failure(error.to_error_body()),
    };

    eprintln!(
        "Signing in to {origin} as {}.",
        credentials
            .username
            .as_deref()
            .unwrap_or(credentials.account_id.as_str())
    );
    eprintln!("Device label: {}.", credentials.hostname_label);
    // The server resolves and verifies the organisation during exchange. Show
    // it before the confirmation prompt and save the verified values.
    let (Some(verified_organisation_id), Some(verified_organisation_name)) = (
        credentials.organisation_id.as_deref(),
        credentials.organisation_name.as_deref(),
    ) else {
        let _ = client::http::logout(&origin, credentials.refresh_secret.as_str());
        return failure(ClientError::InvalidResponse.to_error_body());
    };
    eprintln!("Verified organisation: {verified_organisation_name} ({verified_organisation_id}).");
    if !options.yes {
        if !io::stdin().is_terminal() {
            let _ = client::http::logout(&origin, credentials.refresh_secret.as_str());
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        eprint!("Save this profile? [y/N] ");
        if io::stderr().flush().is_err() {
            let _ = client::http::logout(&origin, credentials.refresh_secret.as_str());
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).is_err() {
            let _ = client::http::logout(&origin, credentials.refresh_secret.as_str());
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        if !matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES") {
            let _ = client::http::logout(&origin, credentials.refresh_secret.as_str());
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
    }

    let completion = service::LoginCompletion {
        profile: &options.profile,
        origin: &origin,
        issuer: &issuer,
        organisation_id: Some(verified_organisation_id),
        organisation_name: Some(verified_organisation_name),
        account_id: &credentials.account_id,
        username: credentials.username.as_deref(),
        subject: &credentials.subject,
        device_id: &credentials.device_id,
        hostname_label: &credentials.hostname_label,
        refresh_secret: credentials.refresh_secret.as_str(),
        access_token: credentials.access_token.as_str(),
        access_expires_at: &credentials.access_expires_at,
    };
    match service::login_complete(completion) {
        Ok(value) => print_service_value(&value),
        Err(error) => {
            // The daemon could not persist the profile; revoke the exchange so
            // the refresh secret we are about to drop cannot be replayed.
            let _ = client::http::logout(&origin, credentials.refresh_secret.as_str());
            service_failure(error)
        }
    }
}

fn profile_logout(profile: String) -> ExitCode {
    if !client::validate_profile_name(&profile) {
        return failure(ClientError::InvalidProfile.to_error_body());
    }
    service_result(service::profile_logout(&profile))
}

/// Map a server authentication error to a stable local error body. Server
/// descriptions are not echoed; the code set is fixed.
fn auth_server_error(body: &Value) -> ErrorBody {
    let code = body
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match code {
        "invalid_token" => {
            ErrorBody::new("invalid_token", false, "The identity token was rejected.")
        }
        "token_expired" => ErrorBody::new("token_expired", false, "The identity token expired."),
        "nonce_mismatch" => ErrorBody::new(
            "nonce_mismatch",
            false,
            "The identity token did not match this sign-in.",
        ),
        "id_token_replayed" => ErrorBody::new(
            "id_token_replayed",
            false,
            "This identity token was already used.",
        ),
        "refresh_reuse" => ErrorBody::new(
            "refresh_reuse",
            false,
            "The refresh secret was already used; sign in again.",
        ),
        "grant_revoked" => ErrorBody::new(
            "grant_revoked",
            false,
            "The sign-in was revoked; sign in again.",
        ),
        "jwks_unavailable" => ErrorBody::new(
            "jwks_unavailable",
            true,
            "The identity provider keys are unavailable; retry.",
        ),
        "payload_too_large" => ErrorBody::new(
            "payload_too_large",
            false,
            "The sign-in request was too large.",
        ),
        "invalid_payload" => ErrorBody::new(
            "invalid_payload",
            false,
            "The service rejected the sign-in payload.",
        ),
        "invalid_request" => ErrorBody::new(
            "invalid_request",
            false,
            "The service rejected the sign-in request.",
        ),
        _ => ErrorBody::new(
            "invalid_response",
            false,
            "The service returned an invalid response.",
        ),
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
        "missing_context" | "ambiguous_binding" | "unknown_binding" => 3,
        "channel_stopped"
        | "binding_disabled"
        | "service_unavailable"
        | "credential_store_unavailable"
        | "jwks_unavailable"
        | "service_paused"
        | "session_limit" => 4,
        "session_required" | "session_invalid" | "session_expired" | "session_revoked"
        | "membership_revoked" | "action_not_allowed" | "operator_forbidden" => 5,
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

fn tui() -> ExitCode {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return failure(ErrorBody::new(
            "tui_required",
            false,
            "The live terminal requires an interactive terminal.",
        ));
    }
    let color = std::env::var_os("NO_COLOR").is_none();
    match crate::tui::run(color) {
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
  postquay tui                  Open the live local operator view and controls.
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
  postquay serve --config PATH  Run the private self-hosted server.
                                Requires an absolute data_dir in the TOML config.
  postquay login --profile NAME --origin URL [--organisation ID]
                [--device-code] [--yes]
                                Sign in through the configured identity provider.
  postquay profile logout --profile NAME
                                Sign out a saved profile and delete its credential.
  postquay channel create NAME --agent AGENT
                                Create a local channel and its first agent.
  postquay channel start NAME   Mark a local channel running.
  postquay channel stop NAME    Mark a local channel stopped.
  postquay bind PATH --channel NAME --agent AGENT
                                Bind a workspace root to a channel and agent.
  postquay session launch --binding BINDING_UUID [--ttl SECONDS] -- PROGRAM ARGS
                                Launch a program with an approved local session.
  postquay session revoke SESSION_ID
                                Revoke an approved local session.
  postquay agent context --json Read the session binding.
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

Agent commands require an operator-approved session. Launch a tool with
`postquay session launch --binding BINDING_UUID -- PROGRAM`; the session
capability is passed through a protected inherited handle, never argv,
environment or logs. A session pins one binding, channel generation, agent,
instance, allowed actions and expiry. Restart or revoke invalidates it; launch
a new session to continue. Direct agent commands fail with session_required.
Linux session handles are implemented; macOS and Windows session launch is
deferred to F-065. The foreground service is available on Unix and Windows.
Login installation is implemented for Linux systemd user units; macOS and
Windows login integration is deferred to F-065. Local context, send, reply,
inbox, thread and receipt are implemented; other agent commands fail closed
until the agent API exists. Messages are synthetic, plaintext and local only.
Only `postquay demo` opens sample data. `postquay serve --config PATH` runs
the private self-hosted server. It binds loopback only unless
allow_non_loopback is set, prints one JSON readiness line after migrations and
the writer are up, and exposes public health routes plus the auth routes
(/v1/auth/config, /v1/auth/exchange, /v1/auth/refresh, /v1/auth/logout) and the
authenticated GET /v1/session. Sign-in uses the configured OIDC issuer with
browser PKCE or the device code flow; tokens are opaque and only hashes are
stored server-side. Refresh secrets live in the OS credential store, never in
a plaintext file. TLS termination, organisation membership, tenant isolation
and remote data routes are not implemented yet (F-020 onward). Native server
acceptance is Linux-only for now; macOS and Windows are cross-checked with
Clippy and their native acceptance is deferred.
`postquay tui` reads bounded
operator snapshots from the running local daemon and applies explicit keyboard
actions: create a channel, bind a workspace, start or stop a channel, and pause
or resume local scheduling. It never changes agent session identity. A stale,
overflowing or uncertain view blocks mutations until a refresh reconciles it;
detach and refresh stay responsive. The live terminal is rejected inside an
approved agent session. Linux controls are implemented; macOS and Windows
terminal integration is deferred to F-065.
"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_documented_service_exit_codes() {
        assert_eq!(service_exit_code("missing_context"), 3);
        assert_eq!(service_exit_code("ambiguous_binding"), 3);
        assert_eq!(service_exit_code("unknown_binding"), 3);
        assert_eq!(service_exit_code("channel_stopped"), 4);
        assert_eq!(service_exit_code("binding_disabled"), 4);
        assert_eq!(service_exit_code("service_unavailable"), 4);
        assert_eq!(service_exit_code("service_paused"), 4);
        assert_eq!(service_exit_code("session_limit"), 4);
        assert_eq!(service_exit_code("session_required"), 5);
        assert_eq!(service_exit_code("session_invalid"), 5);
        assert_eq!(service_exit_code("session_expired"), 5);
        assert_eq!(service_exit_code("session_revoked"), 5);
        assert_eq!(service_exit_code("membership_revoked"), 5);
        assert_eq!(service_exit_code("action_not_allowed"), 5);
        assert_eq!(service_exit_code("operator_forbidden"), 5);
        assert_eq!(service_exit_code("stale_generation"), 6);
        assert_eq!(service_exit_code("invalid_payload"), 2);
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn routes_serve_with_a_config_path() {
        match route(&args(&["serve", "--config", "/tmp/server.toml"]), false) {
            Route::Serve(path) => assert_eq!(path, "/tmp/server.toml"),
            _ => panic!("expected the serve route"),
        }
    }

    #[test]
    fn serve_without_a_config_or_with_extra_options_fails_closed() {
        match route(&args(&["serve"]), false) {
            Route::Failure(error) => assert_eq!(error.code, "missing_config"),
            _ => panic!("expected missing_config"),
        }
        for values in [
            &["serve", "--config"][..],
            &["serve", "/tmp/server.toml"][..],
            &["serve", "--config", "/tmp/server.toml", "extra"][..],
        ] {
            match route(&args(values), false) {
                Route::Failure(error) => assert_eq!(error.code, "unsupported_command"),
                _ => panic!("expected unsupported_command for {values:?}"),
            }
        }
    }

    #[test]
    fn serve_is_forbidden_inside_an_agent_session() {
        match route(&args(&["serve", "--config", "/tmp/server.toml"]), true) {
            Route::Failure(error) => assert_eq!(error.code, "operator_forbidden"),
            _ => panic!("expected operator_forbidden"),
        }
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
