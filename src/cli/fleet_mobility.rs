//! Explicit role moves, coordinator changes and audited project lock actions.

use super::*;

pub(super) struct Options {
    project: Option<String>,
    profile: Option<String>,
    action: Action,
}

enum Action {
    RoleClaim {
        role: String,
        move_lease: bool,
        harness: String,
        resume: Option<String>,
        operation: String,
        expected_epoch: Option<i64>,
    },
    Bound(Value),
    Project(Value),
    Promote {
        role: String,
        expected: Option<i64>,
    },
    Standby {
        expected: Option<i64>,
    },
}

pub(super) fn route(noun: &str, args: &[String]) -> Route {
    parse(noun, args).map_or_else(Route::Failure, Route::FleetMobility)
}

fn parse(noun: &str, args: &[String]) -> Result<Options, ErrorBody> {
    let (command, args) = args.split_first().ok_or_else(ErrorBody::missing_command)?;
    let (flags, switches): (&[&str], &[&str]) = match (noun, command.as_str()) {
        ("role", "claim") => (
            &[
                "harness",
                "resume-command",
                "operation-id",
                "expected-epoch",
            ],
            &["force-handover", "json"],
        ),
        ("topic", "create") => (&[], &["json"]),
        ("role", "ack") | ("lock", "acquire" | "list") => (&[], &["json"]),
        ("role", "check") => (&["coordinator-revision"], &["json"]),
        ("lock", "release") => (&["operation-id"], &["json"]),
        ("sequence", "create") => (&["start", "prefix"], &["json"]),
        ("lock", "reclaim") => (&["reason"], &["force", "json"]),
        ("coordinator", "configure") => (
            &["deputies", "heartbeat-seconds", "grace-seconds"],
            &["standby", "json"],
        ),
        ("coordinator", "grant" | "claim") => (&["expected-revision"], &["json"]),
        _ => return Err(ErrorBody::unsupported()),
    };
    let flags = [flags, &["project", "profile"]].concat();
    let (words, mut flags, enabled) = parse_command_args(args, &flags, switches)?;
    let project = flags.remove("project");
    let profile = flags.remove("profile");
    if project
        .as_deref()
        .is_some_and(|name| !crate::names::is_valid_short_name(name))
    {
        return Err(ErrorBody::invalid_request());
    }
    let mut number = |key| {
        flags
            .remove(key)
            .map(|text| {
                text.parse::<i64>()
                    .ok()
                    .filter(|n| *n >= 0)
                    .ok_or_else(ErrorBody::invalid_request)
            })
            .transpose()
    };
    let action = match (noun, command.as_str(), words.as_slice()) {
        ("role", "claim", [role])
            if project.is_some() && crate::names::is_valid_short_name(role) =>
        {
            let expected_epoch = number("expected-epoch")?;
            let move_lease = enabled.contains("force-handover");
            let explicit_operation = flags.remove("operation-id");
            if !move_lease && (expected_epoch.is_some() || explicit_operation.is_some()) {
                return Err(ErrorBody::invalid_request());
            }
            Action::RoleClaim {
                role: role.clone(),
                move_lease,
                expected_epoch,
                harness: flags.remove("harness").unwrap_or_else(|| "auto".into()),
                resume: flags.remove("resume-command"),
                operation: explicit_operation.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            }
        }
        ("role", "ack", [seq]) => Action::Bound(json!({"kind": "ack",
            "seq": seq.parse::<i64>().ok().filter(|n| *n >= 0).ok_or_else(ErrorBody::invalid_request)?})),
        ("role", "check", []) => Action::Bound(json!({
            "kind": "check", "coordinator_revision": number("coordinator-revision")?,
        })),
        ("coordinator", "configure", [role]) if crate::names::is_valid_short_name(role) => {
            let heartbeat = number("heartbeat-seconds")?;
            let grace = number("grace-seconds")?;
            let deputies = flags
                .remove("deputies")
                .map(|values| values.split(',').map(str::to_owned).collect::<Vec<_>>())
                .unwrap_or_default();
            Action::Project(
                json!({"kind": "configure", "role": role, "deputies": deputies,
                "heartbeat_seconds": heartbeat, "standby_grace_seconds": grace, "standby": enabled.contains("standby")}),
            )
        }
        ("coordinator", "grant", [role]) if crate::names::is_valid_short_name(role) => {
            Action::Promote {
                role: role.clone(),
                expected: number("expected-revision")?,
            }
        }
        ("coordinator", "claim", []) => Action::Standby {
            expected: number("expected-revision")?,
        },
        ("topic", "create", [topic]) => {
            Action::Project(json!({"kind": "topic_create", "topic": topic}))
        }
        ("lock", "list", []) => Action::Project(json!({"kind": "lock_list"})),
        ("lock", "acquire", [key]) => Action::Bound(json!({"kind": "lock_acquire", "key": key})),
        ("lock", "release", [key]) => {
            let operation = flags
                .remove("operation-id")
                .ok_or_else(ErrorBody::invalid_request)?;
            Action::Bound(json!({"kind": "lock_release", "key": key, "operation_id": operation}))
        }
        ("sequence", "create", [name]) => {
            let start = number("start")?.unwrap_or(1);
            Action::Project(
                json!({"kind": "sequence_create", "name": name, "start": start,
                "prefix": flags.remove("prefix")}),
            )
        }
        ("lock", "reclaim", [key]) if enabled.contains("force") => {
            let reason = flags
                .remove("reason")
                .ok_or_else(ErrorBody::invalid_request)?;
            Action::Project(
                json!({"kind": "lock_reclaim", "key": key, "reason": reason, "force": true}),
            )
        }
        _ => return Err(ErrorBody::invalid_request()),
    };
    Ok(Options {
        project,
        profile,
        action,
    })
}

pub(super) fn route_agent(args: &[String]) -> Route {
    parse_agent(args).map_or_else(Route::Failure, Route::AgentFleet)
}

fn parse_agent(args: &[String]) -> Result<Value, ErrorBody> {
    match args {
        [command, action, rest @ ..]
            if matches!(
                (command.as_str(), action.as_str()),
                ("lock", "release") | ("sequence", "take")
            ) =>
        {
            let allowed: &[&str] = if command == "sequence" {
                &["operation-id", "count"]
            } else {
                &["operation-id"]
            };
            let (words, mut flags, switches) = parse_command_args(rest, allowed, &["json"])?;
            let [name] = words.as_slice() else {
                return Err(ErrorBody::invalid_request());
            };
            let operation = flags
                .remove("operation-id")
                .filter(|id| uuid::Uuid::parse_str(id).is_ok())
                .filter(|_| switches.contains("json"))
                .ok_or_else(ErrorBody::invalid_request)?;
            if command == "lock" {
                return Ok(json!({"kind": "lock_release", "key": name, "operation_id": operation}));
            }
            let count = flags
                .remove("count")
                .map(|value| value.parse::<u32>())
                .transpose()
                .map_err(|_| ErrorBody::invalid_request())?
                .unwrap_or(1);
            if !(1..=100).contains(&count) {
                return Err(ErrorBody::invalid_request());
            }
            Ok(
                json!({"kind": "sequence_take", "input": {"name": name, "count": count, "operation_id": operation}}),
            )
        }
        [command, rest @ ..] if command == "ack" => {
            let (words, _, switches) = parse_command_args(rest, &[], &["topic", "json"])?;
            let [seq] = words.as_slice() else {
                return Err(ErrorBody::invalid_request());
            };
            let seq = seq
                .parse::<i64>()
                .ok()
                .filter(|seq| *seq >= 0)
                .ok_or_else(ErrorBody::invalid_request)?;
            Ok(json!({"kind": "ack", "seq": seq, "topic": switches.contains("topic")}))
        }
        [command, action, rest @ ..] if command == "job" => {
            if !matches!(action.as_str(), "start" | "progress" | "finish") {
                return Err(ErrorBody::unsupported());
            }
            let (words, mut flags, _) =
                parse_command_args(rest, &["label", "stage", "percent"], &["json"])?;
            if !words.is_empty() {
                return Err(ErrorBody::invalid_request());
            }
            let label = flags
                .remove("label")
                .ok_or_else(ErrorBody::invalid_request)?;
            let percent = flags
                .remove("percent")
                .map(|text| {
                    text.parse::<u64>()
                        .ok()
                        .filter(|value| *value <= 100)
                        .ok_or_else(ErrorBody::invalid_request)
                })
                .transpose()?;
            Ok(
                json!({"kind": "job", "job": {"action": action, "label": label,
                     "stage": flags.remove("stage"), "percent": percent}}),
            )
        }
        [command, action, rest @ ..] if command == "topic" => {
            let (words, _, _) = parse_command_args(rest, &[], &["json"])?;
            match (action.as_str(), words.as_slice()) {
                ("subscribe", [topic]) => Ok(json!({"kind": "topic_subscribe", "topic": topic})),
                ("show", [id]) => Ok(json!({"kind": "topic_read", "message_id": id})),
                _ => Err(ErrorBody::unsupported()),
            }
        }
        _ => Err(ErrorBody::invalid_request()),
    }
}

fn missing_fleet() -> ExitCode {
    failure(ErrorBody::new(
        "missing_context",
        false,
        "Choose a project or run the command from a bound fleet workspace.",
    ))
}

fn scoped(
    options: &Options,
    bound: bool,
) -> Result<(String, String, Option<crate::fleet_binding::FleetBinding>), ExitCode> {
    if bound || options.project.is_none() {
        let (profile, binding) = onboard::current_fleet_binding()?.ok_or_else(missing_fleet)?;
        if options
            .profile
            .as_ref()
            .is_some_and(|name| name != &profile)
            || options
                .project
                .as_ref()
                .is_some_and(|name| name != &binding.project)
        {
            return Err(failure(ErrorBody::invalid_request()));
        }
        return Ok((profile, binding.project.clone(), Some(binding)));
    }
    let profile = onboard::choose_profile(options.profile.clone())?
        .ok_or_else(|| failure(ErrorBody::unknown_profile()))?;
    Ok((
        profile,
        options.project.clone().ok_or_else(missing_fleet)?,
        None,
    ))
}

fn view(profile: &str, project: &str) -> Result<Value, ExitCode> {
    let view = onboard::data(service::fleet(
        profile,
        json!({"action": "view", "project": project}),
    ))?;
    if view["stale"] == true {
        return Err(failure(ErrorBody::remote_unavailable()));
    }
    Ok(view)
}

fn revision(profile: &str, project: &str, expected: Option<i64>) -> Result<i64, ExitCode> {
    match expected {
        Some(revision) => Ok(revision),
        None => view(profile, project)?["coordinator"]["coordinator_revision"]
            .as_i64()
            .ok_or_else(missing_fleet),
    }
}

fn request(profile: &str, project: &str, operation: Value) -> Result<Value, service::ServiceError> {
    service::fleet(
        profile,
        json!({"action": "mobility", "project": project, "operation": operation}),
    )
}

pub(super) fn run(options: Options) -> ExitCode {
    execute(&options).unwrap_or_else(|exit| exit)
}

fn send_bound(
    profile: &str,
    binding: crate::fleet_binding::FleetBinding,
    operation: Value,
) -> Result<Value, service::ServiceError> {
    match session::inherited().and_then(|inherited| inherited.capability.as_deref()) {
        Some(capability) => service::fleet_agent(capability, operation),
        None => service::fleet(profile, binding.request(operation)),
    }
}

fn execute(options: &Options) -> Result<ExitCode, ExitCode> {
    if session::inherited().is_some()
        && !matches!(options.action, Action::Bound(_) | Action::Standby { .. })
    {
        return Err(failure(ErrorBody::operator_forbidden()));
    }
    onboard::ensure_service(false)?;
    let needs_binding = matches!(options.action, Action::Bound(_) | Action::Standby { .. });
    let (profile, project, binding) = scoped(options, needs_binding)?;
    let answer = match &options.action {
        Action::RoleClaim { role, move_lease, harness, resume, operation, expected_epoch } => {
            let folder = onboard::current_folder()?;
            let host = workspace_setup::select(&folder, harness).map_err(failure)?;
            let agent = onboard::data(service::fleet(
                &profile, json!({"action": "attach", "project": project, "agent": role}),
            ))?;
            let agent = agent["agent"].as_str().ok_or_else(|| failure(ErrorBody::invalid_payload()))?;
            let mut registration = workspace_setup::fleet_registration(&folder, host, &project, role);
            if let Some(resume) = resume {
                registration["resume_command"] = json!(resume);
            }
            let result = if *move_lease {
                let snapshot = view(&profile, &project)?;
                let epoch = expected_epoch.or_else(|| role_epoch(&snapshot, role)).ok_or_else(missing_fleet)?;
                let fields = registration.as_object_mut().expect("registration object");
                for key in ["action", "project", "role"] {
                    fields.remove(key);
                }
                request(&profile, &project, json!({"kind": "handover", "role": role,
                    "operation_id": operation, "expected_epoch": epoch, "restore_epoch": snapshot["restore_epoch"],
                    "workspace": registration}))
            } else {
                service::fleet(&profile, registration)
            }.map_err(service_failure)?;
            if result["ok"] != true {
                return Ok(print_service_value(&result));
            }
            let lease = &result["data"];
            let epoch = lease["lease_epoch"].as_i64().or_else(|| role_epoch(lease, role))
                .ok_or_else(|| failure(ErrorBody::invalid_payload()))?;
            let lease = json!({"lease_epoch": epoch, "restore_epoch": lease["restore_epoch"]});
            onboard::finish_fleet_binding(&folder, host, &profile, &project, role, agent, &lease)?;
            return Ok(print_service_value(&result));
        }
        Action::Bound(operation) => {
            let binding = binding.ok_or_else(missing_fleet)?;
            send_bound(&profile, binding, operation.clone())
        }
        Action::Project(operation) => request(&profile, &project, operation.clone()),
        Action::Promote { role, expected } => request(&profile, &project, json!({
            "kind": "promote", "role": role, "expected_revision": revision(&profile, &project, *expected)?,
        })),
        Action::Standby { expected } => {
            let binding = binding.ok_or_else(missing_fleet)?;
            send_bound(&profile, binding, json!({
                "kind": "standby", "expected_revision": revision(&profile, &project, *expected)?,
            }))
        }
    }.map_err(service_failure)?;
    Ok(print_service_value(&answer))
}

fn role_epoch(view: &Value, role: &str) -> Option<i64> {
    view["roles"]
        .as_array()?
        .iter()
        .find(|item| item["role"] == role)?["lease_epoch"]
        .as_i64()
}
