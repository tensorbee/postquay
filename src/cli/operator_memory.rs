//! Bound-folder task and review commands for the local operator.

use super::{
    Route, failure, folder_operator_binding, parse_command_args, service_result, stdin_payload,
};
use crate::{domain::ErrorBody, service, task_checkout};
use serde_json::{Value, json};
use std::process::ExitCode;

pub(super) enum Input {
    Value(Value),
    Stdin,
}

pub(super) fn route(group: &str, args: &[String]) -> Route {
    let Some((verb, args)) = args.split_first() else {
        return Route::Failure(ErrorBody::missing_command());
    };
    let (command, input) = match (group, verb.as_str()) {
        ("task", "list") => ("task_operator_list", cursor(args)),
        ("task", "show") => ("task_operator_open", task_id(args)),
        ("task", "resume") => ("task_operator_open", task_resume(args)),
        ("task", "create") => ("task_operator_create", stdin(args)),
        ("task", "archive") => ("task_operator_archive", stdin(args)),
        ("task", "remove-preview") => ("task_operator_remove_preview", task_id(args)),
        ("task", "remove") => ("task_operator_remove", stdin(args)),
        ("task", "share-destinations") => ("task_operator_share_destinations", empty(args)),
        ("task", "share-preview") => ("task_operator_share_preview", stdin(args)),
        ("task", "share-confirm") => ("task_operator_share_confirm", stdin(args)),
        ("task", "shared-status") => ("task_operator_shared_status", empty(args)),
        ("task", "shared-manage") => ("task_operator_shared_manage", stdin(args)),
        ("task", "shared-evict") => ("task_operator_shared_evict", stdin(args)),
        ("review", "list") => ("review_operator_list", cursor(args)),
        ("review", "show") => ("review_operator_show", review(args)),
        ("preferences", "list") => ("personal_preferences_list", empty(args)),
        ("preferences", "save") => ("personal_preferences_save", stdin(args)),
        ("preferences", "remove") => ("personal_preferences_remove", stdin(args)),
        _ => return Route::Failure(ErrorBody::unsupported()),
    };
    match input {
        Ok(input) => Route::OperatorMemory { command, input },
        Err(error) => Route::Failure(error),
    }
}

fn empty(args: &[String]) -> Result<Input, ErrorBody> {
    read_flags(args, &[]).map(|_| Input::Value(json!({})))
}

fn cursor(args: &[String]) -> Result<Input, ErrorBody> {
    let mut flags = read_flags(args, &["after"])?;
    Ok(Input::Value(json!({"after": flags.remove("after")})))
}

fn task_id(args: &[String]) -> Result<Input, ErrorBody> {
    let task = read_flags(args, &["id"])?
        .remove("id")
        .ok_or_else(ErrorBody::invalid_payload)?;
    Ok(Input::Value(json!({"task_id": task})))
}

fn task_resume(args: &[String]) -> Result<Input, ErrorBody> {
    let (words, mut values, switches) = parse_command_args(
        args,
        &["id", "review", "revision"],
        &["json", "focused", "preview", "explain-omissions"],
    )?;
    if !words.is_empty() {
        return Err(ErrorBody::unsupported());
    }
    let task = values.remove("id").ok_or_else(ErrorBody::invalid_payload)?;
    let review = values.remove("review");
    let view = super::briefing_view(&mut values, &switches);
    let mut payload = json!({"task_id": task});
    if switches.contains("focused") || review.is_some() || view.requested() {
        payload["focus"] = json!({"review_id":review,"view":view});
    }
    Ok(Input::Value(payload))
}

fn review(args: &[String]) -> Result<Input, ErrorBody> {
    let mut flags = read_flags(args, &["id", "pass"])?;
    let id = flags.remove("id").ok_or_else(ErrorBody::invalid_payload)?;
    let pass = flags
        .remove("pass")
        .map(|value| {
            value
                .parse::<i64>()
                .ok()
                .filter(|number| *number > 0)
                .ok_or_else(ErrorBody::invalid_payload)
        })
        .transpose()?;
    Ok(Input::Value(json!({"review_id": id, "pass": pass})))
}

fn read_flags(
    args: &[String],
    flags: &[&str],
) -> Result<std::collections::HashMap<String, String>, ErrorBody> {
    let (positionals, values, _) = parse_command_args(args, flags, &["json"])?;
    if !positionals.is_empty() {
        return Err(ErrorBody::unsupported());
    }
    Ok(values)
}

fn stdin(args: &[String]) -> Result<Input, ErrorBody> {
    let (positionals, _, switches) = parse_command_args(args, &[], &["stdin", "json"])?;
    if !positionals.is_empty() || !switches.contains("stdin") {
        return Err(ErrorBody::unsupported());
    }
    Ok(Input::Stdin)
}

pub(super) fn run(command: &str, input: Input) -> ExitCode {
    let input = match input {
        Input::Value(value) => value,
        Input::Stdin => match stdin_payload() {
            Ok(value) => value,
            Err(error) => return failure(error),
        },
    };
    if command.starts_with("personal_preferences_") {
        return service_result(service::personal_preferences(command, input));
    }
    let (binding, _) = match folder_operator_binding() {
        Ok(binding) => binding,
        Err(exit) => return exit,
    };
    let result = service::task_operator(command, &binding, input);
    if command == "task_operator_open" {
        return service_result(result.map(|value| task_checkout::annotate_response(value, false)));
    }
    service_result(result)
}
