//! Operator command line for project creation, grants and fleet inspection.

use super::*;

pub(super) struct Options {
    project: Option<String>,
    profile: Option<String>,
    action: Value,
}

pub(super) fn route(args: &[String], project_command: bool) -> Route {
    let options = if project_command {
        let Some((action, args)) = args.split_first() else {
            return Route::Failure(ErrorBody::missing_command());
        };
        let Ok((positionals, mut flags, _)) =
            parse_command_args(args, &["profile", "agent"], &["json"])
        else {
            return Route::Failure(ErrorBody::invalid_request());
        };
        let profile = flags.remove("profile");
        let (project, action) = match (
            action.as_str(),
            positionals.as_slice(),
            flags.remove("agent"),
        ) {
            ("create", [project], Some(agent)) if crate::names::is_valid_short_name(&agent) => {
                (project, json!({"action": "create", "agent": agent}))
            }
            ("grant", [project, account], None) if crate::server::is_uuid(account) => (
                project,
                json!({"action": "grant", "member_account": account}),
            ),
            _ => return Route::Failure(ErrorBody::invalid_request()),
        };
        Options {
            project: Some(project.clone()),
            profile,
            action,
        }
    } else {
        let Ok((positionals, mut flags, _)) =
            parse_command_args(args, &["profile", "project"], &["json"])
        else {
            return Route::Failure(ErrorBody::invalid_request());
        };
        if !positionals.is_empty() {
            return Route::Failure(ErrorBody::invalid_request());
        }
        Options {
            project: flags.remove("project"),
            profile: flags.remove("profile"),
            action: json!({"action": "view"}),
        }
    };
    if options
        .project
        .as_deref()
        .is_some_and(|name| !crate::names::is_valid_short_name(name))
    {
        return Route::Failure(ErrorBody::invalid_request());
    }
    Route::Fleet(options)
}

pub(super) fn policy_route(args: &[String]) -> Route {
    let Some((action, args)) = args.split_first() else {
        return Route::Failure(ErrorBody::missing_command());
    };
    let Ok((positionals, mut flags, switches)) =
        parse_command_args(args, &["profile", "project"], &["stdin", "json"])
    else {
        return Route::Failure(ErrorBody::invalid_request());
    };
    let project = flags.remove("project");
    if action != "set"
        || !positionals.is_empty()
        || !switches.contains("stdin")
        || project
            .as_deref()
            .is_some_and(|name| !crate::names::is_valid_short_name(name))
    {
        return Route::Failure(ErrorBody::invalid_request());
    }
    Route::Fleet(Options {
        project,
        profile: flags.remove("profile"),
        action: json!({"action": "content_policy_set"}),
    })
}

pub(super) fn run(options: Options) -> ExitCode {
    run_fleet(options).unwrap_or_else(|exit| exit)
}

fn run_fleet(mut options: Options) -> Result<ExitCode, ExitCode> {
    if options.action["action"] == "content_policy_set" {
        let policy = stdin_payload().map_err(failure)?;
        let rules: crate::content_guard::Rules = serde_json::from_value(policy)
            .map_err(|_| failure(crate::content_guard::invalid_policy()))?;
        rules.compile().map_err(failure)?;
        onboard::ensure_service(false)?;
        let profile = onboard::choose_profile(options.profile)?
            .ok_or_else(|| failure(ErrorBody::unknown_profile()))?;
        options.action["policy"] = json!(rules);
        options.action["project"] = json!(options.project);
        return Ok(service_result(service::fleet(&profile, options.action)));
    }
    onboard::ensure_service(false)?;
    if options.project.is_none() {
        let (profile, project) = onboard::current_fleet()?.ok_or_else(|| {
            failure(ErrorBody::new(
                "missing_context",
                false,
                "Name the project with --project or run from a fleet workspace.",
            ))
        })?;
        if options
            .profile
            .as_ref()
            .is_some_and(|requested| requested != &profile)
        {
            return Err(failure(ErrorBody::invalid_request()));
        }
        options.profile = Some(profile);
        options.project = Some(project);
    }
    let profile = onboard::choose_profile(options.profile)?
        .ok_or_else(|| failure(ErrorBody::unknown_profile()))?;
    options.action["project"] = json!(options.project);
    let answer = service::fleet(&profile, options.action).map_err(service_failure)?;
    if !for_a_person() || answer["ok"] != true {
        return Ok(print_service_value(&answer));
    }
    let view = &answer["data"];
    println!(
        "Fleet {}",
        shown(view["project"].as_str().unwrap_or_default())
    );
    if view["stale"] == true {
        println!(
            "Server unreachable. Showing the view checked at {}.",
            shown(view["checked_at"].as_str().unwrap_or_default())
        );
    }
    if let Some(roles) = view["roles"].as_array() {
        for role in roles {
            let field = |key: &str| shown(role[key].as_str().unwrap_or_default());
            println!(
                "  {}  {}  {}  {}  {}",
                field("role"),
                field("status"),
                field("machine_name"),
                field("harness"),
                field("repo")
            );
            println!("    {}  {}", field("branch"), field("worktree_path"));
            println!("    {}", field("resume_command"));
        }
    }
    Ok(ExitCode::SUCCESS)
}
