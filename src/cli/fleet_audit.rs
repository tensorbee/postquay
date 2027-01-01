//! Operator search and explicit Markdown export.

use super::*;

pub(super) struct Options {
    profile: Option<String>,
    input: Value,
    markdown: bool,
}

pub(super) fn route(verb: &str, args: &[String]) -> Route {
    let parsed = (|| {
        let allowed: &[&str] = if verb == "search" {
            &["profile", "project", "limit"]
        } else {
            &["profile", "export"]
        };
        let (words, mut flags, switches) = parse_command_args(args, allowed, &["json"])?;
        let profile = flags.remove("profile");
        let [value] = words.as_slice() else {
            return Err(ErrorBody::invalid_request());
        };
        let (input, markdown) = if verb == "search" {
            let limit = flags
                .remove("limit")
                .map(|value| value.parse::<u32>())
                .transpose()
                .map_err(|_| ErrorBody::invalid_request())?;
            (
                json!({"kind":"search","query":value,"project":flags.remove("project"),"limit":limit}),
                false,
            )
        } else if flags.get("export").is_some_and(|format| format == "md")
            && !switches.contains("json")
            && crate::server::is_uuid(value)
        {
            (json!({"kind":"export","thread_id":value}), true)
        } else {
            return Err(ErrorBody::invalid_request());
        };
        Ok(Options {
            profile,
            input,
            markdown,
        })
    })();
    parsed.map_or_else(Route::Failure, Route::FleetAudit)
}

pub(super) fn run(options: Options) -> ExitCode {
    let result = (|| {
        onboard::ensure_service(false)?;
        let profile = onboard::choose_profile(options.profile)?
            .ok_or_else(|| failure(ErrorBody::unknown_profile()))?;
        let result = service::fleet(&profile, json!({"action":"audit","input":options.input}))
            .map_err(service_failure)?;
        if options.markdown && result["ok"] == true {
            let markdown = result["data"]["markdown"]
                .as_str()
                .ok_or_else(|| failure(ErrorBody::invalid_payload()))?;
            io::stdout()
                .lock()
                .write_all(markdown.as_bytes())
                .map_err(|_| ExitCode::FAILURE)?;
            return Ok(ExitCode::SUCCESS);
        }
        Ok(print_service_value(&result))
    })();
    result.unwrap_or_else(|exit| exit)
}
