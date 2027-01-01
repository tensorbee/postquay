//! Local Git observations for a task resume. The CLI supplies the approved binding root.
use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const READ_LIMIT: u64 = 4096;
const TIMEOUT: Duration = Duration::from_secs(3);

fn git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    run_git(root, args, READ_LIMIT)
}

pub fn run_git(root: &Path, args: &[&str], limit: u64) -> Option<Vec<u8>> {
    run_git_before(root, args, limit, Instant::now() + TIMEOUT)
}

pub fn run_git_before(
    root: &Path,
    args: &[&str],
    limit: u64,
    deadline: Instant,
) -> Option<Vec<u8>> {
    let deadline = deadline.min(Instant::now() + TIMEOUT);
    if Instant::now() >= deadline {
        return None;
    }
    let mut child = Command::new("git")
        .current_dir(root)
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let (send, reader) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut output = Vec::new();
        let result = stdout
            .take(limit + 1)
            .read_to_end(&mut output)
            .map(|_| output);
        let _ = send.send(result);
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(15));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let output = reader
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?
        .ok()?;
    (status.success() && output.len() as u64 <= limit).then_some(output)
}

pub fn observe(root: &Path) -> Value {
    let Some(head) = git(root, &["rev-parse", "--verify", "HEAD"]).and_then(|bytes| {
        let head = std::str::from_utf8(&bytes).ok()?.trim();
        ((head.len() == 40 || head.len() == 64)
            && head.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| head.to_owned())
    }) else {
        return json!({"state": "unavailable", "head": null, "dirty": null});
    };
    let dirty = git(
        root,
        &["status", "--porcelain=v1", "--untracked-files=normal"],
    )
    .map(|status| !status.is_empty());
    let state = match dirty {
        Some(true) => "dirty",
        Some(false) => "clean",
        None => "unverified",
    };
    json!({"state": state, "head": head, "dirty": dirty})
}

/// Add local Git observations to a memory read while keeping the daemon's data.
pub fn annotate_response(mut envelope: Value, shared: bool) -> Value {
    if envelope["ok"] != true {
        return envelope;
    }
    if let Some(root) = envelope.pointer("/context/root").and_then(Value::as_str) {
        let root = std::path::PathBuf::from(root);
        if shared {
            annotate_shared(&root, &mut envelope["data"]);
        } else {
            let binding = envelope
                .pointer("/context/binding")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(packet) = envelope["data"].get_mut("focused_briefing") {
                let mut checkout = observe(&root);
                checkout["worktree"] = json!(root);
                checkout["binding_id"] = json!(binding);
                crate::focused_briefing::observe(packet, checkout, binding.as_deref(), Some(&root));
                crate::focused_briefing::update_revision_match(&mut envelope["data"]);
            } else {
                annotate(&root, binding.as_deref(), &mut envelope["data"]);
            }
        }
    }
    envelope
}

pub fn annotate_shared(root: &Path, data: &mut Value) {
    let checkout = observe(root);
    let commit = data["events"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .filter_map(|event| event["record"]["commit"].as_str())
        .find(|commit| crate::task_memory::valid_commit(commit))
        .map(str::to_owned);
    if let Some(commit) = commit {
        let reference = format!("{commit}^{{commit}}");
        let available = git(root, &["cat-file", "-e", &reference]).is_some();
        data["saved_checkout"] = json!({"commit": commit, "available": available});
    }
    data["checkout"] = checkout;
}

pub(crate) fn unavailable_references<'a>(
    references: &'a Value,
    root: Option<&Path>,
) -> Vec<&'a str> {
    references
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|reference| {
            !root.is_some_and(|base| {
                base.join(reference)
                    .canonicalize()
                    .is_ok_and(|path| path.starts_with(base))
            })
        })
        .collect()
}

pub fn annotate(root: &Path, binding: Option<&str>, data: &mut Value) {
    let checkout = observe(root);
    let canonical = root.canonicalize().ok();
    let mut latest_check = "unverified";
    let mut found_check = false;
    if let Some(events) = data["events"].as_array_mut() {
        for event in events {
            let local = binding.is_some() && event["author"]["binding_id"].as_str() == binding;
            let head = event["base_commit"].as_str();
            let observed_head = checkout["head"].as_str();
            let revision = match (head, observed_head, local) {
                (Some(saved), Some(current), true) if saved.eq_ignore_ascii_case(current) => {
                    "matches"
                }
                (Some(_), Some(_), true) => "moved",
                (_, _, false) => "other_worktree",
                _ => "unverified",
            };
            let missing = if local {
                unavailable_references(&event["references"], canonical.as_deref())
            } else {
                Vec::new()
            };
            if local && !found_check && event["kind"] == "check" {
                found_check = true;
                latest_check = match (
                    revision,
                    checkout["dirty"].as_bool(),
                    event["checkout_dirty"].as_bool(),
                    missing.is_empty(),
                ) {
                    ("matches", Some(false), Some(false), true) => "current_claim",
                    ("moved", _, _, _)
                    | (_, Some(true), _, _)
                    | (_, _, Some(true), _)
                    | (_, _, _, false) => "needs_rerun",
                    _ => "unverified",
                };
            }
            event["verification"] =
                json!({"revision": revision, "unavailable_references": missing});
        }
    }
    data["checkout"] = checkout;
    data["latest_check"] = json!(latest_check);
}

#[cfg(test)]
#[path = "../tests/support/git.rs"]
mod fixture_git;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_observation_tracks_commits_and_dirty_workspace() {
        let root = tempfile::tempdir().expect("workspace");
        assert_eq!(observe(root.path())["state"], "unavailable");
        let setup = |args: &[&str]| {
            let output = fixture_git::fixture(root.path())
                .args([
                    "-c",
                    "user.name=Synthetic",
                    "-c",
                    "user.email=synthetic@example.invalid",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()
                .expect("local Git");
            assert!(output.status.success(), "{output:?}");
        };
        setup(&["init", "--quiet", "--template="]);
        setup(&["commit", "--quiet", "--allow-empty", "-m", "initial"]);
        let workspace = root.path().join("nested");
        std::fs::create_dir(&workspace).expect("bound subdirectory");
        let first = observe(&workspace);
        assert_eq!(first["state"], "clean");
        std::fs::write(root.path().join("reference.txt"), "synthetic").expect("file");
        let dirty = observe(&workspace);
        assert_eq!(dirty["state"], "dirty");
        assert_eq!(dirty["head"], first["head"]);
        setup(&["add", "reference.txt"]);
        setup(&["commit", "--quiet", "-m", "reference"]);
        let second = observe(&workspace);
        assert_eq!(second["state"], "clean");
        assert_ne!(first["head"], second["head"]);
    }
}
