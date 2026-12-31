//! Channel coordination commands for the operator's own remote profile.

use super::{Route, failure, parse_command_args, service_result, stdin_payload};
use crate::{domain::ErrorBody, service};
use std::process::ExitCode;
use uuid::Uuid;

pub(super) enum Action {
    Inspect,
    Grant(String),
    Preview,
    Apply,
    Receipt(String),
}

pub(super) struct Command {
    profile: String,
    channel: String,
    action: Action,
}

pub(super) fn route(verb: &str, args: &[String]) -> Route {
    match parse(verb, args) {
        Ok(command) => Route::OperatorCoordination(command),
        Err(error) => Route::Failure(error),
    }
}

fn parse(verb: &str, args: &[String]) -> Result<Command, ErrorBody> {
    let (positionals, mut values, switches) =
        parse_command_args(args, &["profile", "channel"], &["stdin", "yes", "json"])?;
    let profile = values
        .remove("profile")
        .ok_or_else(ErrorBody::unsupported)?;
    let channel = values
        .remove("channel")
        .ok_or_else(ErrorBody::unsupported)?;
    let stdin = switches.contains("stdin");
    let confirmed = switches.contains("yes");
    let action = match (verb, positionals.as_slice(), stdin, confirmed) {
        ("inspect", [], false, false) => Action::Inspect,
        ("grant", [target], false, true) if Uuid::parse_str(target).is_ok() => {
            Action::Grant(target.clone())
        }
        ("transition-preview", [], true, false) => Action::Preview,
        ("transition", [], true, true) => Action::Apply,
        ("receipt", [operation], false, false) if Uuid::parse_str(operation).is_ok() => {
            Action::Receipt(operation.clone())
        }
        ("grant", [_], false, false) | ("transition", [], true, false) => {
            return Err(ErrorBody::confirmation_required());
        }
        _ => return Err(ErrorBody::unsupported()),
    };
    Ok(Command {
        profile,
        channel,
        action,
    })
}

pub(super) fn run(command: Command) -> ExitCode {
    let Command {
        profile,
        channel,
        action,
    } = command;
    let result = match action {
        Action::Inspect => service::coordination_view(&profile, &channel),
        Action::Grant(target) => service::coordination_grant_operator(&profile, &channel, &target),
        Action::Receipt(operation) => service::receipt_operator(&profile, &channel, &operation),
        Action::Preview | Action::Apply => {
            let input = match stdin_payload() {
                Ok(value) => value,
                Err(error) => return failure(error),
            };
            match action {
                Action::Preview => service::transition_preview_operator(&profile, &channel, input),
                _ => service::transition_operator(&profile, &channel, input),
            }
        }
    };
    service_result(result)
}
