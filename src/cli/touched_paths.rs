//! Collect and report touched paths from the local approved checkout.

use super::*;
use crate::sync_paths::{MAX_PATHS, MAX_TOTAL_BYTES, Report};
use std::path::Path;
use std::process::{Command, Stdio};

pub(super) fn route(args: &[String]) -> Route {
    if exact(args, &["--stdin", "--json"]) {
        return Route::AgentFleetRequest("sync_check");
    }
    let parsed = (|| {
        let (mut paths, mut flags, switches) = parse_command_args(
            args,
            &["repo", "branch", "paths"],
            &["json", "clear", "from-git"],
        )?;
        let repo = flags.remove("repo");
        let branch = flags.remove("branch");
        let first = flags.remove("paths");
        let clear = switches.contains("clear");
        if !switches.contains("json") {
            return Err(ErrorBody::json_required());
        }
        if switches.contains("from-git") {
            if clear || first.is_some() || !paths.is_empty() {
                return Err(ErrorBody::invalid_request());
            }
            return Ok(Route::AgentSyncCheckGit { repo, branch });
        }
        let (Some(repo), Some(branch)) = (repo, branch) else {
            return Err(ErrorBody::invalid_request());
        };
        match (clear, first) {
            (true, None) if paths.is_empty() => {}
            (false, Some(first)) => paths.insert(0, first),
            _ => return Err(ErrorBody::invalid_request()),
        }
        let report = Report {
            repo,
            branch,
            paths,
        };
        if !report.valid() {
            return Err(ErrorBody::invalid_payload());
        }
        Ok(Route::AgentFleet(operation(report)))
    })();
    parsed.unwrap_or_else(Route::Failure)
}

pub(super) fn from_git(
    session: Option<&str>,
    repo: Option<&str>,
    branch: Option<&str>,
) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    let context = match service::context(session) {
        Ok(value) if value["ok"] == true => value,
        Ok(error) => return print_service_value(&error),
        Err(error) => return service_failure(error),
    };
    let result = (|| {
        let root = Path::new(
            context["context"]["root"]
                .as_str()
                .ok_or_else(git_unavailable)?,
        );
        let git_root = workspace_setup::git(root, &["rev-parse", "--show-toplevel"])
            .ok_or_else(git_unavailable)?;
        if Path::new(&git_root).canonicalize().ok().as_deref() != Some(root) {
            return Err(git_unavailable());
        }
        let current_branch = workspace_setup::git(root, &["symbolic-ref", "--short", "-q", "HEAD"])
            .ok_or_else(git_unavailable)?;
        let actual_repo = workspace_setup::repository_name(root);
        if repo.is_some_and(|name| name != actual_repo)
            || branch.is_some_and(|name| name != current_branch)
        {
            return Err(ErrorBody::invalid_request());
        }
        let report = Report {
            repo: actual_repo,
            branch: current_branch,
            paths: git_paths(root)?,
        };
        if !report.valid() {
            return Err(ErrorBody::invalid_payload());
        }
        Ok(report)
    })();
    match result {
        Ok(report) => service_result(service::fleet_agent(session, operation(report))),
        Err(error) => failure(error),
    }
}

fn operation(report: Report) -> Value {
    json!({"kind": "sync_check", "input": report})
}

fn git_paths(root: &Path) -> Result<Vec<String>, ErrorBody> {
    let mut child = Command::new("git")
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| git_unavailable())?;
    let mut output = Vec::new();
    let max_bytes = MAX_TOTAL_BYTES + 4 * MAX_PATHS;
    let read = child
        .stdout
        .take()
        .expect("piped Git status")
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut output);
    if read.is_err() || output.len() > max_bytes {
        let _ = child.kill();
        let _ = child.wait();
        return Err(ErrorBody::invalid_payload());
    }
    if !child.wait().map_err(|_| git_unavailable())?.success() {
        return Err(git_unavailable());
    }
    if output.is_empty() {
        return Ok(Vec::new());
    }
    let output = output.strip_suffix(&[0]).ok_or_else(git_unavailable)?;
    output
        .split(|byte| *byte == 0)
        .map(|line| {
            let path = line.get(3..).ok_or_else(git_unavailable)?;
            String::from_utf8(path.to_vec()).map_err(|_| ErrorBody::invalid_payload())
        })
        .collect()
}

fn git_unavailable() -> ErrorBody {
    ErrorBody::new(
        "invalid_request",
        false,
        "Use --from-git from an approved repository-root workspace with a checked-out branch.",
    )
}
