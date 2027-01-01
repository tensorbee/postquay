//! The short path for a person: `connect`, `here` and `run`.
//!
//! These join the existing operator commands into the few steps someone needs
//! on day one. Every question has a suggested answer that Enter accepts, and
//! `--yes` accepts all of them. Without a terminal they never wait for input.

use super::{antigravity_acp, workspace_setup, *};
use crate::names::is_valid_short_name;
use std::path::Path;
use std::time::{Duration, Instant};

const STATUS_WAIT: Duration = Duration::from_secs(5);
const SERVICE_START_WAIT: Duration = Duration::from_secs(10);

pub(super) struct ConnectOptions {
    /// The pasted link, or `None` with `origin` when a script key is on stdin.
    link: Option<String>,
    origin: Option<String>,
    profile: Option<String>,
    yes: bool,
    json: bool,
}

pub(super) struct HereOptions {
    profile: Option<String>,
    channel: Option<String>,
    agent: Option<String>,
    local: bool,
    yes: bool,
    /// `profile` was connected just now, and nobody asked to move this folder.
    just_connected: bool,
    project_role: Option<(String, String)>,
    harness: Option<String>,
}

pub(super) struct WebOptions {
    profile: Option<String>,
    print: bool,
}

pub(super) fn route_web(args: &[String]) -> Route {
    match parse_command_args(args, &["profile"], &["print"]) {
        Ok((positionals, mut values, switches)) if positionals.is_empty() => {
            Route::Web(WebOptions {
                profile: values.remove("profile"),
                print: switches.contains("print"),
            })
        }
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

pub(super) fn route_connect(args: &[String]) -> Route {
    let invalid = || Route::Failure(ClientError::InvalidConnectArgs.to_error_body());
    let Ok((positionals, mut values, switches)) =
        parse_command_args(args, &["profile", "origin"], &["key-stdin", "yes", "json"])
    else {
        return invalid();
    };
    let origin = values.remove("origin");
    let by_key = switches.contains("key-stdin");
    let link = match (positionals.as_slice(), by_key, &origin) {
        ([link], false, None) => Some(link.clone()),
        ([], true, Some(_)) => None,
        _ => return invalid(),
    };
    Route::Connect(ConnectOptions {
        link,
        origin,
        profile: values.remove("profile"),
        yes: switches.contains("yes"),
        json: switches.contains("json"),
    })
}

pub(super) fn route_here(args: &[String]) -> Route {
    match parse_command_args(
        args,
        &["profile", "channel", "agent", "project", "role", "harness"],
        &["local", "yes"],
    ) {
        // A channel on this computer only belongs to no server.
        Ok((_, values, switches))
            if switches.contains("local") && values.contains_key("profile") =>
        {
            Route::Failure(ErrorBody::invalid_request())
        }
        Ok((positionals, mut values, switches)) if positionals.is_empty() => {
            let project_role = match (values.remove("project"), values.remove("role")) {
                (None, None) => None,
                (Some(project), Some(role))
                    if is_valid_short_name(&project) && is_valid_short_name(&role) =>
                {
                    Some((project, role))
                }
                _ => return Route::Failure(ErrorBody::invalid_request()),
            };
            let harness = values
                .remove("harness")
                .or_else(|| project_role.as_ref().map(|_| "auto".to_owned()));
            if harness
                .as_deref()
                .is_some_and(|host| !workspace_setup::valid_harness(host))
            {
                return Route::Failure(ErrorBody::invalid_request());
            }
            Route::Here(HereOptions {
                profile: values.remove("profile"),
                channel: values
                    .remove("channel")
                    .or_else(|| project_role.as_ref().map(|(project, _)| project.clone())),
                agent: values
                    .remove("agent")
                    .or_else(|| project_role.as_ref().map(|(_, role)| role.clone())),
                local: switches.contains("local"),
                yes: switches.contains("yes"),
                just_connected: false,
                project_role,
                harness,
            })
        }
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

/// `https://HOST/join/CODE` split into its origin and code.
fn parse_link(link: &str) -> Result<(String, String), ClientError> {
    let url = url::Url::parse(link.trim()).map_err(|_| ClientError::InvalidConnectArgs)?;
    let code = url
        .path()
        .strip_prefix("/join/")
        .filter(|code| crate::server::people::is_code(code))
        .ok_or(ClientError::InvalidConnectArgs)?
        .to_owned();
    let mut origin = url.clone();
    origin.set_path("");
    Ok((client::validate_origin(origin.as_str())?, code))
}

/// The profile is named after the organisation; people rarely need to see it.
fn profile_name_for(organisation: &str) -> String {
    let name: String = crate::server::people::handle_for(organisation)
        .chars()
        .skip_while(|character| !character.is_ascii_alphabetic())
        .take(client::MAX_PROFILE_NAME - 3)
        .collect();
    let name = name.trim_end_matches('-');
    if client::validate_profile_name(name) {
        name.to_owned()
    } else {
        "server".to_owned()
    }
}

fn is_interactive() -> bool {
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

/// Ask with a suggested answer. `None` means input ended.
fn ask(question: &str, suggestion: &str) -> Option<String> {
    eprint!("{question} [{suggestion}] ");
    io::stderr().flush().ok()?;
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).ok()? == 0 {
        return None;
    }
    let answer = answer.trim();
    Some(if answer.is_empty() {
        suggestion.to_owned()
    } else {
        answer.to_owned()
    })
}

fn ask_yes(question: &str) -> bool {
    ask(question, "Y/n").is_some_and(|answer| {
        answer == "Y/n" || matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes")
    })
}

/// Turn a service reply into its data, or into the error to print.
pub(super) fn data(result: Result<Value, service::ServiceError>) -> Result<Value, ExitCode> {
    let value = result.map_err(service_failure)?;
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(value.get("data").cloned().unwrap_or(Value::Null))
    } else {
        Err(print_service_value(&value))
    }
}

fn error_code(value: &Value) -> &str {
    value
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Whether a service runs that will take a command. One that was told to stop
/// refuses everything for a moment, or closes the connection.
fn service_answers() -> bool {
    match service::snapshot() {
        Ok(answer) => error_code(&answer) != "service_unavailable",
        Err(
            service::ServiceError::Unavailable
            | service::ServiceError::Io(_)
            | service::ServiceError::Ended { .. },
        ) => false,
        Err(_) => true,
    }
}

/// Make sure the local service is running, starting it in the background if
/// needed. A person at a terminal is also offered to start it at every login.
pub(super) fn ensure_service(interactive: bool) -> Result<(), ExitCode> {
    if service_answers() {
        return Ok(());
    }
    if interactive
        && !crate::supervisor::is_installed().unwrap_or(true)
        && ask_yes("Start Postquay when you log in?")
        && let Err(error) = service::install_at_login()
    {
        eprintln!("It could not be set to start at login: {error}");
    }
    let program =
        std::env::current_exe().map_err(|_| service_failure(service::ServiceError::Unavailable))?;
    let mut started = service::background_start(&program)
        .spawn()
        .map_err(|_| service_failure(service::ServiceError::Unavailable))?;
    // It may first wait for the service that was stopped just before.
    let mut deadline = Instant::now() + crate::self_update::STOP_TIMEOUT + SERVICE_START_WAIT;
    let mut ended = false;
    while Instant::now() < deadline {
        if service_answers() {
            return Ok(());
        }
        // Another one was faster, a new release took over, or it cannot start.
        if !ended && matches!(started.try_wait(), Ok(Some(_))) {
            ended = true;
            deadline = Instant::now() + SERVICE_START_WAIT;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(service_failure(service::ServiceError::Unavailable))
}

pub(super) fn connect(options: ConnectOptions) -> ExitCode {
    run_connect(options).unwrap_or_else(|code| code)
}

fn finish_connect(
    saved: Result<Value, service::ServiceError>,
    revoke_unsaved: impl FnOnce(),
) -> Result<Value, ExitCode> {
    match saved {
        Ok(value) if value["ok"] == true => Ok(value),
        result => {
            // Only an explicit refusal establishes that the new credential was
            // not saved. Losing the daemon's reply can happen after commit.
            if result.as_ref().is_ok_and(|value| value["ok"] == false) {
                revoke_unsaved();
            }
            Err(service_result(result))
        }
    }
}

fn run_connect(options: ConnectOptions) -> Result<ExitCode, ExitCode> {
    let client_failure = |error: ClientError| {
        if matches!(error, ClientError::ServiceUnavailable) {
            return failure(ErrorBody::new(
                error.code(),
                error.retryable(),
                "The team server did not answer. Check its address with the operator. On this workstation, run postquay doctor --setup from your checkout.",
            ));
        }
        failure(error.to_error_body())
    };
    let interactive = !options.yes && !options.json && is_interactive();

    // What is being presented, and the organisation it belongs to.
    let (origin, field, secret, organisation, organisation_id) = match &options.link {
        Some(link) => {
            let (origin, code) = parse_link(link).map_err(client_failure)?;
            let preview = client::http::invite_preview(&origin, &code).map_err(client_failure)?;
            if preview.status != 200 {
                return Err(failure(auth_server_error(preview.status, &preview.body)));
            }
            if preview.body.get("connects").and_then(Value::as_bool) != Some(true) {
                let adds_passkey =
                    preview.body.get("adds_passkey").and_then(Value::as_bool) == Some(true);
                return Err(failure(ErrorBody::new(
                    "invite_consumed",
                    false,
                    if adds_passkey {
                        "This link can only set up signing in now. Open it in your browser."
                    } else {
                        "This link was already used. Choose Connect a computer in the web app, or ask for a new link."
                    },
                )));
            }
            let organisation = text(&preview.body, "organisation").to_owned();
            let organisation_id = text(&preview.body, "organisation_id").to_owned();
            (
                origin,
                "invite",
                zeroize::Zeroizing::new(code),
                organisation,
                organisation_id,
            )
        }
        // Only the server knows which organisation a key belongs to.
        None => {
            let origin = client::validate_origin(options.origin.as_deref().unwrap_or_default())
                .map_err(client_failure)?;
            let mut key = zeroize::Zeroizing::new(String::new());
            io::stdin()
                .take(1024)
                .read_to_string(&mut key)
                .map_err(|_| client_failure(ClientError::InvalidConnectArgs))?;
            let key = zeroize::Zeroizing::new(key.trim().to_owned());
            (origin, "key", key, String::new(), String::new())
        }
    };

    ensure_service(interactive)?;
    let by_link = options.link.is_some();
    let known = match options.profile {
        Some(profile) if client::validate_profile_name(&profile) => {
            checked_profiles(&|entry| entry.name == profile)?;
            Some(profile)
        }
        Some(_) => return Err(client_failure(ClientError::InvalidProfile)),
        None if by_link => Some(free_profile(&organisation, &organisation_id, &origin)?),
        None => None,
    };

    // The credential store must be usable before the link is used up.
    let preflight = |profile: &str| data(service::login_preflight(profile, &origin));
    let known = match known {
        Some(profile) => Some((preflight(&profile)?, profile)),
        None => None,
    };
    let mut body = Map::new();
    body.insert(field.into(), json!(secret.as_str()));
    // A script key already belongs to a computer; a link connects this one.
    if by_link {
        let mut device = Map::new();
        device.insert("hostname_label".into(), json!(client::suggested_hostname()));
        device.insert("platform".into(), json!(client::platform()));
        if let Some(device_id) = known
            .as_ref()
            .and_then(|(answer, _)| answer.get("device_id"))
            .and_then(Value::as_str)
            .filter(|value| Uuid::parse_str(value).is_ok())
        {
            device.insert("device_id".into(), json!(device_id));
        }
        body.insert("device".into(), Value::Object(device));
    }
    let response = client::http::exchange(&origin, &Value::Object(body)).map_err(client_failure)?;
    if response.status != 200 {
        return Err(failure(auth_server_error(response.status, &response.body)));
    }
    let credentials = client::http::parse_credentials(&response.body).map_err(client_failure)?;
    let profile = match known {
        Some((_, profile)) => profile,
        // A key can be used again, so nothing is lost when this refuses.
        None => {
            let profile = free_profile(
                credentials.organisation_name.as_deref().unwrap_or_default(),
                credentials.organisation_id.as_deref().unwrap_or_default(),
                &origin,
            )?;
            preflight(&profile)?;
            profile
        }
    };
    let saved = service::login_complete(service::LoginCompletion {
        profile: &profile,
        origin: &origin,
        organisation_id: credentials.organisation_id.as_deref(),
        organisation_name: credentials.organisation_name.as_deref(),
        account_id: &credentials.account_id,
        username: credentials.username.as_deref(),
        subject: &credentials.subject,
        device_id: &credentials.device_id,
        hostname_label: &credentials.hostname_label,
        refresh_secret: credentials.refresh_secret.as_str(),
        access_token: credentials.access_token.as_str(),
        access_expires_at: &credentials.access_expires_at,
    });
    let value = finish_connect(saved, || {
        if by_link {
            let _ = client::http::logout(&origin, credentials.refresh_secret.as_str());
        }
    })?;
    if options.json {
        super::print_json(&value);
        return Ok(ExitCode::SUCCESS);
    }
    // The local service picks another name when this link was for someone else.
    let profile = value
        .get("data")
        .map(|data| text(data, "profile").to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or(profile);
    println!(
        "Connected to {} as {}.",
        super::shown(credentials.organisation_name.as_deref().unwrap_or(&origin)),
        super::shown(
            credentials
                .username
                .as_deref()
                .unwrap_or(&credentials.subject)
        )
    );
    // A home folder holds every project, so it is not one itself.
    if interactive && current_folder().is_ok_and(|folder| !is_home(&folder)) {
        return Ok(here(HereOptions {
            profile: Some(profile),
            channel: None,
            agent: None,
            local: false,
            yes: false,
            just_connected: true,
            project_role: None,
            harness: None,
        }));
    }
    println!("Next, open the checkout on this workstation and run postquay here.");
    println!("For a fleet role, use postquay here --project PROJECT --role ROLE --harness NAME.");
    println!("This binds the checkout and installs its skill and MCP configuration.");
    Ok(ExitCode::SUCCESS)
}

/// The saved profiles. This computer may not know yet that the server
/// disconnected the wanted one, so ask the server for something and give the
/// answer a moment to be recorded.
fn checked_profiles(wanted: &dyn Fn(&SavedProfile) -> bool) -> Result<Vec<SavedProfile>, ExitCode> {
    let mut profiles = saved_profiles()?;
    if let Some(existing) = profiles
        .iter()
        .find(|entry| wanted(entry) && entry.connected)
    {
        let answer = service::web_link(&existing.name).map_err(service_failure)?;
        // Only a refused sign-in is about to change what is saved here.
        let refused = matches!(
            answer.pointer("/error/code").and_then(Value::as_str),
            Some("reauth_required" | "grant_revoked" | "device_revoked" | "account_disabled")
        );
        let deadline = Instant::now() + STATUS_WAIT;
        while refused
            && profiles
                .iter()
                .any(|entry| wanted(entry) && entry.connected)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(100));
            profiles = saved_profiles()?;
        }
    }
    Ok(profiles)
}

/// The profile this link belongs in: the one it had before, if this computer
/// was disconnected from that organisation, or else the next free name.
fn free_profile(
    organisation: &str,
    organisation_id: &str,
    origin: &str,
) -> Result<String, ExitCode> {
    // The organisation may have been renamed, so its name does not identify it.
    let same = |profile: &SavedProfile| {
        profile.origin == origin
            && (organisation_id.is_empty() || profile.organisation_id == organisation_id)
    };
    let profiles = checked_profiles(&same)?;
    if let Some(existing) = profiles
        .iter()
        .find(|profile| same(profile) && profile.connected)
    {
        return Err(failure(ErrorBody::new(
            "profile_exists",
            false,
            format!(
                "This computer is already connected to {}. To connect again, first run: postquay profile logout --profile {}",
                existing.organisation, existing.name
            ),
        )));
    }
    if let Some(existing) = profiles.iter().find(|profile| same(profile)) {
        return Ok(existing.name.clone());
    }
    let wanted = profile_name_for(organisation);
    let mut name = wanted.clone();
    let mut number = 2;
    while profiles.iter().any(|profile| profile.name == name) {
        name = format!("{wanted}-{number}");
        number += 1;
    }
    Ok(name)
}

struct SavedProfile {
    name: String,
    origin: String,
    organisation: String,
    organisation_id: String,
    connected: bool,
    /// The server ended this connection; only a new link brings it back.
    needs_link: bool,
}

fn saved_profiles() -> Result<Vec<SavedProfile>, ExitCode> {
    let listed = data(service::profile_list(true))?;
    Ok(listed
        .get("profiles")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| SavedProfile {
                    name: text(row, "name").to_owned(),
                    origin: text(row, "origin").to_owned(),
                    organisation: text(row, "organisation_name").to_owned(),
                    organisation_id: text(row, "organisation_id").to_owned(),
                    connected: text(row, "desired_state") == "signed_in"
                        && text(row, "observed_state") != "reauth_required",
                    needs_link: text(row, "desired_state") == "signed_in"
                        && text(row, "observed_state") == "reauth_required",
                })
                .collect()
        })
        .unwrap_or_default())
}

/// The one connected server, or none when there is no single one.
fn offered_profile() -> Result<Option<String>, ExitCode> {
    let mut connected = saved_profiles()?
        .into_iter()
        .filter(|profile| profile.connected);
    let only = connected.next().filter(|_| connected.next().is_none());
    Ok(only.map(|profile| profile.name))
}

/// The named server, or the only connected one. `None` means this computer was
/// never connected, or its person signed out. One that the server disconnected
/// is an error: carrying on without it would quietly work only on this computer.
pub(super) fn choose_profile(named: Option<String>) -> Result<Option<String>, ExitCode> {
    let (mut connected, others): (Vec<_>, Vec<_>) = saved_profiles()?
        .into_iter()
        .filter(|profile| named.as_ref().is_none_or(|name| *name == profile.name))
        .partition(|profile| profile.connected);
    if connected.is_empty()
        && let Some(ended) = others.iter().find(|profile| profile.needs_link)
    {
        return Err(failure(ErrorBody::new(
            "reauth_required",
            false,
            format!(
                "This computer was disconnected from {}. Get a new link from Computers in the web app, or ask whoever runs the server, then run: postquay connect LINK",
                ended.organisation
            ),
        )));
    }
    if named.is_some() {
        if connected.is_empty()
            && let Some(ended) = others.first()
        {
            return Err(failure(ErrorBody::new(
                "reauth_required",
                false,
                format!(
                    "This computer is signed out of {}. Get a link from Computers in the web app, or ask whoever runs the server, then run: postquay connect LINK",
                    ended.organisation
                ),
            )));
        }
        return Ok(named);
    }
    if connected.len() > 1 {
        let names = connected
            .iter()
            .map(|profile| format!("{} ({})", profile.name, profile.organisation))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(failure(ErrorBody::new(
            "unknown_profile",
            false,
            format!(
                "You are connected to several servers: {names}. Choose one with --profile NAME."
            ),
        )));
    }
    Ok(connected.pop().map(|profile| profile.name))
}

/// Open the server's web app, already signed in to look around.
pub(super) fn web(options: WebOptions) -> ExitCode {
    let opened = (|| {
        ensure_service(is_interactive())?;
        let profile = choose_profile(options.profile)?.ok_or_else(|| {
            failure(ErrorBody::new(
                "unknown_profile",
                false,
                "This computer is not connected to a server. Ask your administrator for a link, then run: postquay connect LINK",
            ))
        })?;
        let link = data(service::web_link(&profile))?;
        Ok::<_, ExitCode>(text(&link, "url").to_owned())
    })();
    let url = match opened {
        Ok(url) => url,
        Err(code) => return code,
    };
    if options.print || client::open_browser(&url).is_err() {
        println!("{}", super::shown(&url));
    } else {
        println!("Opened the web app in your browser.");
    }
    ExitCode::SUCCESS
}

/// One folder's link to a channel, as the local service reports it.
struct FolderBinding {
    binding_id: String,
    channel: String,
    agent: String,
    /// The server the channel is on; `None` means it is only on this computer.
    profile: Option<String>,
    /// Somebody stopped the channel, so nothing arrives.
    stopped: bool,
    /// The person left the channel or was removed from it.
    left: bool,
    /// The channel was archived for everyone.
    archived: bool,
    /// This folder or the nearest parent that is set up.
    folder: PathBuf,
}

fn binding_for(folder: &Path) -> Result<Option<FolderBinding>, ExitCode> {
    data(service::folder_binding(&folder.to_string_lossy())).map(|found| read_binding(&found))
}

pub(super) fn current_fleet_binding()
-> Result<Option<(String, crate::fleet_binding::FleetBinding)>, ExitCode> {
    let Some(binding) = binding_for(&current_folder()?)? else {
        return Ok(None);
    };
    let fleet =
        crate::fleet_binding::read(&binding.folder, &binding.binding_id).map_err(failure)?;
    Ok(binding.profile.zip(fleet))
}

pub(super) fn current_fleet() -> Result<Option<(String, String)>, ExitCode> {
    current_fleet_binding()
        .map(|selection| selection.map(|(profile, fleet)| (profile, fleet.project)))
}

fn read_binding(found: &Value) -> Option<FolderBinding> {
    let binding = found.get("binding").filter(|binding| !binding.is_null())?;
    Some(FolderBinding {
        binding_id: text(binding, "binding_id").to_owned(),
        channel: text(binding, "channel").to_owned(),
        agent: text(binding, "agent").to_owned(),
        profile: binding
            .get("profile")
            .and_then(Value::as_str)
            .map(str::to_owned),
        stopped: text(binding, "desired") == "stopped",
        left: binding["left"] == true,
        archived: binding["archived"] == true,
        folder: PathBuf::from(text(binding, "folder")),
    })
}

/// True for the folder that holds everything, where one project is unlikely.
fn is_home(folder: &Path) -> bool {
    folder.parent().is_none()
        || ["HOME", "USERPROFILE"].iter().any(|name| {
            std::env::var_os(name)
                .and_then(|home| PathBuf::from(home).canonicalize().ok())
                .is_some_and(|home| home == folder)
        })
}

pub(super) fn current_folder() -> Result<PathBuf, ExitCode> {
    // The service gets the path as text. One that is not text would be sent as
    // another path, which may be another agent's folder.
    std::env::current_dir()
        .and_then(|folder| folder.canonicalize())
        .ok()
        .filter(|folder| folder.to_str().is_some())
        .ok_or_else(|| failure(invalid_path()))
}

/// A folder name turned into a valid channel or agent name.
fn short_name(value: &str, fallback: &str) -> String {
    // A name with nothing usable gets a made-up handle; a folder gets the
    // fallback instead.
    let handle = if value
        .chars()
        .any(|character| character.is_ascii_alphabetic())
    {
        crate::server::people::handle_for(value)
    } else {
        String::new()
    };
    let name: String = handle
        .chars()
        .skip_while(|character| !character.is_ascii_alphabetic())
        .take(32)
        .collect();
    let name = name.trim_end_matches('-');
    if is_valid_short_name(name) {
        name.to_owned()
    } else {
        fallback.to_owned()
    }
}

/// The name with something added that tells it apart, still short enough.
fn with_suffix(name: &str, suffix: &str) -> String {
    let suffix: String = suffix.chars().take(15).collect();
    let suffix = suffix.trim_end_matches(['-', '_']);
    let kept: String = name.chars().take(31 - suffix.len()).collect();
    format!("{}-{suffix}", kept.trim_end_matches(['-', '_']))
}

/// Another name to suggest for one that is taken.
fn next_name(name: &str) -> String {
    let second = with_suffix(name, "2");
    if second == name {
        with_suffix(name, "3")
    } else {
        second
    }
}

pub(super) fn here(options: HereOptions) -> ExitCode {
    run_here(options).unwrap_or_else(|code| code)
}

fn run_here(options: HereOptions) -> Result<ExitCode, ExitCode> {
    let interactive = !options.yes && is_interactive();
    let folder = current_folder()?;
    let host = options
        .harness
        .as_deref()
        .map(|host| workspace_setup::select(&folder, host))
        .transpose()
        .map_err(failure)?;
    ensure_service(interactive)?;
    let fleet = options.project_role.is_some();
    let folder_name = folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();

    let changes = options.channel.is_some()
        || options.agent.is_some()
        || (options.profile.is_some() && !options.just_connected)
        || options.local
        || host.is_some();
    let found = service::folder_binding(&folder.to_string_lossy()).map_err(service_failure)?;
    let current = if options.channel.is_some() && error_code(&found) == "ambiguous_binding" {
        // Naming one channel is how a person settles it. Any other option would
        // set up a third one and switch off the channels the folder has.
        None
    } else {
        // A parent folder that is set up says nothing about this one.
        read_binding(&data(Ok(found))?).filter(|binding| binding.folder == folder)
    };
    // The folder works with another server. Moving it takes its agent out of
    // that channel.
    let elsewhere = current.as_ref().filter(|binding| {
        options.just_connected && binding.profile.is_some() && binding.profile != options.profile
    });
    let mut profile = None;
    if let Some(binding) = current.as_ref().filter(|_| !changes)
        && binding.profile.is_some()
        && elsewhere.is_none()
    {
        // Nothing arrives, and nothing can be joined, while this computer is
        // signed out.
        choose_profile(binding.profile.clone())?;
    }
    let left = current.as_ref().filter(|binding| !changes && binding.left);
    if let Some(binding) = elsewhere {
        println!(
            "This folder is already set up: agent {} in channel {} on another server ({}).",
            binding.agent,
            binding.channel,
            binding.profile.as_deref().unwrap_or_default()
        );
        if !ask_yes("Use the server you just connected instead?") {
            println!("This folder stays as it is.");
            return Ok(ExitCode::SUCCESS);
        }
        profile = choose_profile(options.profile)?;
    } else if let Some(binding) = left {
        println!(
            "This folder belongs to agent {} in channel {}, but you are no longer in that channel, so nothing arrives.",
            binding.agent, binding.channel
        );
        if !(interactive && ask_yes("Join it again?")) {
            let server = binding
                .profile
                .as_ref()
                .map(|name| format!(" --profile {name}"))
                .unwrap_or_default();
            println!(
                "To join it again: postquay here --channel {}{server}",
                binding.channel
            );
            return Ok(ExitCode::SUCCESS);
        }
        profile = choose_profile(binding.profile.clone())?;
    } else if let Some(binding) = current.as_ref().filter(|_| !changes) {
        println!(
            "This folder is already set up: agent {} in channel {}.",
            binding.agent, binding.channel
        );
        if binding.profile.is_none() {
            // The folder works without a server. When none can be chosen, there
            // is just none to offer.
            profile = if options.just_connected {
                options.profile.clone()
            } else {
                offered_profile()?
            };
        }
        if binding.archived {
            println!(
                "{}",
                archived_text(&binding.channel, binding.profile.as_deref())
            );
            return Ok(ExitCode::SUCCESS);
        }
        let moves = profile.is_some()
            && interactive
            && ask_yes("That channel is only on this computer. Use your server instead?");
        if !moves {
            if profile.is_some() && !interactive {
                println!(
                    "That channel is only on this computer. To use your server: postquay here --channel {}",
                    binding.channel
                );
            }
            if binding.stopped {
                let own = binding.profile.as_deref();
                if !(interactive
                    && ask_yes("That channel is stopped, so nothing arrives. Start it?"))
                {
                    let server = own
                        .map(|name| format!(" --profile {name}"))
                        .unwrap_or_else(|| " --local".to_owned());
                    println!(
                        "That channel is stopped, so nothing arrives. Start it with: postquay channel start {}{server}",
                        binding.channel
                    );
                    return Ok(ExitCode::SUCCESS);
                }
                data(service::start_folder_channel(&binding.channel, own))?;
            }
            println!("Start your agent with: postquay run claude");
            return Ok(ExitCode::SUCCESS);
        }
    } else if let Some(binding) = current
        .as_ref()
        .filter(|_| options.channel.is_none() && options.profile.is_none() && !options.local)
    {
        // Only the agent changes. The channel stays where it is.
        if binding.profile.is_some() {
            profile = choose_profile(binding.profile.clone())?;
        }
    } else if !options.local {
        profile = choose_profile(options.profile)?;
    }

    if fleet && !options.local && profile.is_none() {
        return Err(failure(ErrorBody::new(
            "profile_not_found",
            false,
            "Connect this computer to a server first, or pass --local for a workspace on this device.",
        )));
    }

    if let (Some((project, role)), Some(profile), Some(host)) =
        (&options.project_role, profile.as_deref(), host)
    {
        if options.channel.as_deref() != Some(project) {
            return Err(failure(ErrorBody::invalid_request()));
        }
        let agent = options.agent.as_deref().unwrap_or(role);
        let attached = data(service::fleet(
            profile,
            json!({
                "action": "attach", "project": project, "agent": agent,
            }),
        ))?;
        let agent = attached["agent"]
            .as_str()
            .ok_or_else(|| failure(ErrorBody::invalid_payload()))?;
        let registered = data(service::fleet(
            profile,
            workspace_setup::fleet_registration(&folder, host, project, role),
        ))?;
        let epoch = registered["roles"]
            .as_array()
            .and_then(|roles| {
                roles
                    .iter()
                    .find(|row| row["role"].as_str() == Some(role.as_str()))?
                    .get("lease_epoch")
            })
            .ok_or_else(|| failure(ErrorBody::invalid_payload()))?;
        let lease = json!({"lease_epoch": epoch, "restore_epoch": registered["restore_epoch"]});
        finish_fleet_binding(&folder, host, profile, project, role, agent, &lease)?;
        println!(
            "Ready to work as role {role} in project {project} with {}.",
            host.name
        );
        println!("Launch locally with {}", host.launch());
        return Ok(ExitCode::SUCCESS);
    }

    let (known_channel, known_agent) = current
        .map(|binding| (binding.channel, binding.agent))
        .unzip();
    let mut channel = options
        .channel
        .or(known_channel)
        .unwrap_or_else(|| short_name(&folder_name, "general"));
    if interactive && !fleet {
        eprintln!("Setting up {}", folder.display());
        channel = ask_name("Channel to use?", &channel)?;
    }
    // Two folders often have the same name, and would become one agent.
    let mut suggested = options.agent.is_none() && known_agent.is_none();
    let mut agent = options
        .agent
        .or(known_agent)
        .unwrap_or_else(|| short_name(&folder_name, "agent"));
    if interactive && !fleet {
        agent = ask_name("Name for the agent here?", &agent)?;
    }

    let first_name = agent.clone();
    let mut number = 1;
    let mut tried_with_name = false;
    loop {
        let opened = match &profile {
            Some(profile) => service::channel_open(&channel, profile, &agent),
            None => service::channel_create(&channel, &agent),
        }
        .map_err(service_failure)?;
        if opened.get("ok").and_then(Value::as_bool) == Some(true) {
            break;
        }
        match error_code(&opened) {
            "channel_exists" if opened["error"]["details"]["archived"] == true => {
                let told = archived_text(&channel, profile.as_deref());
                if !interactive || fleet {
                    return Err(failure(ErrorBody::new("channel_not_open", false, told)));
                }
                eprintln!("{told}");
                channel = ask_name("Another channel?", &next_name(&channel))?;
            }
            "channel_exists"
                if suggested && other_folder(&opened["error"]["details"], &folder).is_some() =>
            {
                number += 1;
                let free = with_suffix(&first_name, &number.to_string());
                if interactive {
                    let other =
                        other_folder(&opened["error"]["details"], &folder).unwrap_or_default();
                    eprintln!(
                        "Agent {agent} already works in {other}. With one name, both folders are the same agent and share its messages."
                    );
                    let answer = ask_name("Name for the agent here?", &free)?;
                    suggested = answer != agent;
                    agent = answer;
                } else {
                    agent = free;
                }
            }
            // A channel already on this computer only needs the binding.
            "channel_exists" => break,
            "agent_name_taken" | "agent_name_conflict" if interactive && !fleet => {
                eprintln!(
                    "Someone already uses that agent name in {channel}, or you have another one there."
                );
                agent = ask_name("Another name?", &next_name(&agent))?;
            }
            "agent_name_taken" | "agent_name_conflict" if !fleet && !tried_with_name => {
                tried_with_name = true;
                let host = short_name(&client::suggested_hostname(), "agent");
                agent = with_suffix(&agent, &host);
            }
            "channel_not_open" if interactive && !fleet => {
                eprintln!("{channel} is private or archived.");
                channel = ask_name("Another channel?", &next_name(&channel))?;
            }
            "channel_not_open" => {
                return Err(failure(ErrorBody::new(
                    "channel_not_open",
                    false,
                    format!(
                        "{channel} is private or archived. Name another channel with --channel."
                    ),
                )));
            }
            _ => return Err(print_service_value(&opened)),
        }
    }
    let path = folder.to_string_lossy();
    let bound = service::set_folder(&path, &channel, &agent, profile.as_deref())
        .map_err(service_failure)?;
    if profile.is_some() && error_code(&bound) == "unknown_agent" {
        return Err(failure(ErrorBody::new(
            "one_agent_per_channel",
            false,
            "You already have an agent in that channel, and each person has one per shared channel. Name another channel with --channel, or that agent with --agent.",
        )));
    }
    let bound = data(Ok(bound))?;
    data(service::start_folder_channel(&channel, profile.as_deref()))?;

    if let Some(host) = host {
        let binding = bound["binding_id"]
            .as_str()
            .ok_or_else(|| failure(ErrorBody::invalid_payload()))?;
        let project_role = options
            .project_role
            .as_ref()
            .map(|(project, role)| (project.as_str(), role.as_str()));
        workspace_setup::install(&folder, host, binding, project_role, None).map_err(failure)?;
        println!(
            "Installed the {} skill and local MCP configuration.",
            host.name
        );
        if let Some((project, role)) = project_role {
            println!("Recorded project {project} and role {role} in this workspace.");
        }
    } else if on_path("claude")
        && (options.yes || (interactive && ask_yes("Found Claude Code. Teach it to use Postquay?")))
        && let Err(error) = crate::skills::run(
            crate::skills::Action::Install,
            Some("claude-code"),
            None,
            false,
        )
    {
        eprintln!("The Claude Code skill was not added: {}", error.description);
    }
    println!("Ready: agent {agent} in channel {channel}.");
    if let Some(other) = other_folder(&bound, &folder) {
        println!("Agent {agent} also works in {other}. Both folders share its messages.");
    }
    if profile.is_none() {
        println!("The channel is only on this computer.");
    }
    let launch = host.map_or_else(
        || "postquay run claude".to_owned(),
        workspace_setup::Harness::launch,
    );
    if host.is_some_and(|host| host.name == "antigravity") {
        println!("Use this command in your ACP client: {launch}");
    } else {
        println!("Start your agent with: {launch}");
    }
    println!(
        "If the agent misses a message, check this folder with postquay run postquay agent inbox --json."
    );
    Ok(ExitCode::SUCCESS)
}

pub(super) fn finish_fleet_binding(
    folder: &Path,
    host: workspace_setup::Harness,
    profile: &str,
    project: &str,
    role: &str,
    agent: &str,
    lease: &Value,
) -> Result<(), ExitCode> {
    let bound = data(service::set_folder(
        &folder.to_string_lossy(),
        project,
        agent,
        Some(profile),
    ))?;
    data(service::start_folder_channel(project, Some(profile)))?;
    let binding = bound["binding_id"]
        .as_str()
        .ok_or_else(|| failure(ErrorBody::invalid_payload()))?;
    workspace_setup::install(folder, host, binding, Some((project, role)), Some(lease))
        .map_err(failure)
}

/// Another folder the agent works in, unless that folder is gone or was moved.
fn other_folder(value: &Value, folder: &Path) -> Option<String> {
    value["agent_folders"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|other| Path::new(other) != folder && Path::new(other).is_dir())
        .map(str::to_owned)
}

/// This computer asks the server about a stopped channel only when it is started.
fn archived_text(channel: &str, profile: Option<&str>) -> String {
    let server = profile
        .map(|name| format!(" --profile {name}"))
        .unwrap_or_default();
    format!(
        "Channel {channel} is archived, so nothing arrives. An administrator can restore it. Once it is restored, run: postquay channel start {channel}{server} - and then postquay here again. To use another one: postquay here --channel NAME"
    )
}

fn ask_name(question: &str, suggestion: &str) -> Result<String, ExitCode> {
    loop {
        let Some(answer) = ask(question, suggestion) else {
            return Err(failure(ClientError::ConfirmationRequired.to_error_body()));
        };
        if is_valid_short_name(&answer) {
            return Ok(answer);
        }
        eprintln!("Use up to 32 lowercase letters, digits and hyphens, starting with a letter.");
    }
}

pub(super) fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|folder| {
            folder.join(program).is_file() || folder.join(format!("{program}.exe")).is_file()
        })
    })
}

pub(super) fn setup_checks(requested: Option<&str>) -> Vec<crate::doctor::Check> {
    use crate::doctor::Check;

    let root = std::env::current_dir().ok();
    let found = root
        .as_ref()
        .and_then(|root| service::folder_binding(&root.to_string_lossy()).ok());
    let binding = found
        .as_ref()
        .filter(|value| value["ok"] == true)
        .and_then(|value| read_binding(&value["data"]));
    let workspace = match binding.as_ref() {
        Some(binding) if binding.left || binding.stopped || binding.archived => Check::warn(
            "workspace_binding",
            "inactive_binding",
            "The workspace is bound but inactive. In this checkout, run postquay here.",
        ),
        Some(_) => Check::ok("workspace_binding", "The current workspace is bound."),
        None => Check::warn(
            "workspace_binding",
            "no_active_binding",
            "On the workstation, open the checkout. Run postquay here --local for one computer. For a team, run postquay here --project PROJECT --role ROLE.",
        ),
    };
    let profiles = service::profile_list(false)
        .ok()
        .filter(|value| value["ok"] == true);
    let connection = match (binding.as_ref(), &profiles) {
        (Some(binding), _) if binding.profile.is_none() => Check::ok(
            "server_connection",
            "This local workspace needs no server account.",
        ),
        (_, Some(profiles)) => {
            let matching = profiles["data"]["profiles"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|profile| {
                    binding
                        .as_ref()
                        .and_then(|b| b.profile.as_deref())
                        .is_none_or(|name| profile["name"].as_str() == Some(name))
                })
                .collect::<Vec<_>>();
            if matching
                .iter()
                .any(|profile| profile["observed_state"] == "connected")
            {
                Check::ok(
                    "server_connection",
                    "The local service sees a connected team profile.",
                )
            } else if matching.is_empty() {
                Check::warn(
                    "server_connection",
                    "no_team_profile",
                    "For team setup, run postquay connect with your one-use join link on this workstation.",
                )
            } else {
                Check::warn(
                    "server_connection",
                    "team_connection_unavailable",
                    "The saved team connection is unavailable. Check the server address and reachability, then run postquay doctor --setup again.",
                )
            }
        }
        _ => Check::warn(
            "server_connection",
            "service_unavailable",
            "Start the local service from this checkout with postquay here, then check again.",
        ),
    };
    let host_root = binding
        .as_ref()
        .map(|binding| &binding.folder)
        .or(root.as_ref());
    let host =
        host_root.and_then(|root| workspace_setup::select(root, requested.unwrap_or("auto")).ok());
    let harness = match (host_root, host) {
        (_, None) => Check::warn(
            "harness_delivery",
            "choose_harness",
            "Choose an installed harness with postquay doctor --setup --harness NAME.",
        ),
        (_, Some(host)) if !on_path(host.program) => Check::warn(
            "harness_delivery",
            "harness_not_installed",
            format!(
                "The {} launcher is missing. Install it on this workstation or choose another harness.",
                host.name
            ),
        ),
        (Some(root), Some(host)) if workspace_setup::configured(root, host) => Check::ok(
            "harness_delivery",
            format!(
                "{} is configured for local MCP. Start it here with {}. Automatic wake is unverified.",
                host.name,
                host.launch()
            ),
        ),
        _ => Check::warn(
            "harness_delivery",
            "harness_not_configured",
            "In the checkout, rerun your postquay here command with --harness NAME to write its MCP configuration.",
        ),
    };
    let inbox = if workspace.status == crate::doctor::CheckStatus::Ok {
        Check::ok(
            "manual_inbox",
            "From this checkout, run postquay run postquay agent inbox --json.",
        )
    } else {
        Check::warn(
            "manual_inbox",
            "binding_required",
            "Set up the checkout before opening its manual inbox.",
        )
    };
    vec![workspace, connection, harness, inbox]
}

/// `postquay run PROGRAM`: start it as the agent this folder belongs to.
pub(super) fn run_agent(program: String, args: Vec<String>) -> ExitCode {
    let folder = match current_folder() {
        Ok(folder) => folder,
        Err(code) => return code,
    };
    if let Err(code) = ensure_service(is_interactive()) {
        return code;
    }
    match binding_for(&folder) {
        Ok(Some(binding)) => {
            let (program, args) = if antigravity_acp::uses_adapter(&program, &args, &binding.folder)
            {
                let exe = match std::env::current_exe()
                    .ok()
                    .and_then(|path| path.into_os_string().into_string().ok())
                {
                    Some(exe) => exe,
                    None => return failure(ErrorBody::invalid_payload()),
                };
                let mut forwarded = vec!["agent".to_owned(), "antigravity-acp".to_owned(), program];
                forwarded.extend(args);
                (exe, forwarded)
            } else {
                (program, args)
            };
            session_launch(
                binding.binding_id,
                session::DEFAULT_TTL_SECONDS,
                program,
                args,
                false,
                // A subfolder belongs to the same agent, and the person is in it.
                folder.to_str(),
                (None, None),
            )
        }
        Ok(None) => failure(ErrorBody::new(
            "unknown_binding",
            false,
            "This folder is not set up yet. Run: postquay here",
        )),
        Err(code) => code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_only_revokes_after_a_confirmed_local_refusal() {
        let revoked = std::cell::Cell::new(false);
        let dropped = service::ServiceError::Ended {
            command: "login_complete".to_owned(),
            operation_id: None,
        };
        assert!(finish_connect(Err(dropped), || revoked.set(true)).is_err());
        assert!(!revoked.get());
        let refused =
            json!({"ok":false,"error":{"code":"invalid_payload","description":"fixture"}});
        assert!(finish_connect(Ok(refused), || revoked.set(true)).is_err());
        assert!(revoked.get());
    }

    #[test]
    fn a_link_gives_the_origin_and_code() {
        let code = crate::server::people::new_code();
        for (link, origin) in [
            (
                format!("https://chat.example.com/join/{}", code.as_str()),
                "https://chat.example.com",
            ),
            (
                format!(" http://127.0.0.1:8787/join/{}\n", code.as_str()),
                "http://127.0.0.1:8787",
            ),
        ] {
            let parsed = parse_link(&link).expect("link");
            assert_eq!(parsed, (origin.to_owned(), code.to_string()));
        }
        for link in [
            "https://chat.example.com/join/short".to_owned(),
            format!("https://chat.example.com/{}", code.as_str()),
            format!("http://chat.example.com/join/{}", code.as_str()),
            "not a link".to_owned(),
        ] {
            assert!(parse_link(&link).is_err(), "{link}");
        }
    }

    #[test]
    fn names_from_folders_and_organisations_are_always_valid() {
        for (value, expected) in [
            ("Checkout Web", "checkout-web"),
            ("2024-api", "api"),
            ("__", "agent"),
            ("日本", "agent"),
        ] {
            let name = short_name(value, "agent");
            assert!(is_valid_short_name(&name), "{name}");
            assert_eq!(name, expected, "{value}");
        }
        assert_eq!(profile_name_for("Acme, Inc."), "acme-inc");
        assert_eq!(with_suffix("web", "laptop"), "web-laptop");
        assert_eq!(next_name("web"), "web-2");
        let long = "a".repeat(32);
        let hyphens = format!("{}-----", "a".repeat(27));
        for name in [&long, &hyphens, &format!("{}-2", "a".repeat(30))] {
            for other in [next_name(name), with_suffix(name, &long)] {
                assert!(is_valid_short_name(&other), "{other}");
                assert_ne!(&other, name);
            }
        }
        assert!(client::validate_profile_name(&profile_name_for(
            &"Very Long Organisation Name ".repeat(5)
        )));
    }
}
