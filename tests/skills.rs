//! F-050 acceptance: project-local runtime skill installation.
//!
//! Every test uses a disposable temp project and never runs against this
//! repository or a user-global host directory (S9-R4). No credential, journal
//! or message is read, and the only content is the bundled skill text.

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

const ROOTS: [&str; 5] = [
    ".agents/skills",
    ".claude/skills",
    ".grok/skills",
    ".omp/skills",
    ".pi/skills",
];
const SKILLS: [&str; 2] = ["postquay", "postquay-coordinator"];
const FILES: [&str; 2] = ["SKILL.md", "agents/openai.yaml"];

fn bundled(skill: &str, file: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("skills")
        .join(skill)
        .join(file);
    fs::read(path).expect("the bundled skill source is readable")
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn target(project: &Path, root: &str, skill: &str, file: &str) -> PathBuf {
    project.join(root).join(skill).join(file)
}

/// Run `postquay skills ...` with an explicit `--project` and a disposable
/// `POSTQUAY_HOME` outside the project.
fn run(project: &Path, args: &[&str]) -> Output {
    let home = scratch::dir(format!("pq-skills-home-{}", uuid::Uuid::new_v4()));
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command
        .arg("skills")
        .args(args)
        .arg("--project")
        .arg(project);
    command
        .env("POSTQUAY_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run the postquay binary")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

fn success(output: &Output) -> Value {
    let value = envelope(output);
    assert_eq!(output.status.code(), Some(0), "expected success: {value}");
    assert_eq!(value["ok"].as_bool(), Some(true), "{value}");
    assert_eq!(value["context"]["service"].as_str(), Some("operator"));
    value["data"].clone()
}

fn failure(output: &Output, exit: i32, code: &str) -> Value {
    let value = envelope(output);
    assert_eq!(output.status.code(), Some(exit), "{value}");
    assert_eq!(value["ok"].as_bool(), Some(false), "{value}");
    assert_eq!(value["error"]["code"].as_str(), Some(code), "{value}");
    assert_eq!(
        value["error"]["retryable"].as_bool(),
        Some(false),
        "{value}"
    );
    assert!(output.stderr.is_empty(), "no diagnostics in JSON mode");
    value
}

/// A recursive snapshot of a tree: files and symlink targets by relative path.
fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

fn walk(root: &Path, dir: &Path, map: &mut BTreeMap<String, Vec<u8>>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("read a fixture directory")
        .map(|entry| entry.expect("directory entry"))
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .expect("entry is under the root")
            .to_string_lossy()
            .replace('\\', "/");
        let metadata = fs::symlink_metadata(&path).expect("entry metadata");
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&path).expect("symlink target");
            map.insert(
                format!("{relative}@link"),
                target.to_string_lossy().as_bytes().to_vec(),
            );
        } else if metadata.is_dir() {
            map.insert(format!("{relative}/"), Vec::new());
            walk(root, &path, map);
        } else {
            map.insert(relative, fs::read(&path).expect("fixture file bytes"));
        }
    }
}

fn manifest(project: &Path) -> Value {
    let text =
        fs::read_to_string(project.join(".postquay/skills.json")).expect("the manifest exists");
    serde_json::from_str(&text).expect("the manifest is JSON")
}

fn modified(path: &Path) -> std::time::SystemTime {
    fs::metadata(path)
        .expect("target metadata")
        .modified()
        .expect("target mtime")
}

fn host_root(host: &str) -> &'static str {
    match host {
        "claude-code" => ".claude/skills",
        "grok" => ".grok/skills",
        "omp" => ".omp/skills",
        "pi" => ".pi/skills",
        _ => ".agents/skills",
    }
}

/// The four managed files under one root.
fn managed_paths(project: &Path, root: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for skill in SKILLS {
        for file in FILES {
            paths.push(target(project, root, skill, file));
        }
    }
    paths
}

#[test]
fn each_host_writes_the_documented_paths_with_the_embedded_bytes() {
    for host in [
        "codex",
        "antigravity",
        "opencode",
        "claude-code",
        "grok",
        "omp",
        "pi",
    ] {
        let project = TempDir::new().expect("temp project");
        let data = success(&run(project.path(), &["install", "--host", host, "--json"]));
        assert_eq!(data["state"].as_str(), Some("installed"), "{host}");
        let roots = data["roots"].as_array().expect("roots");
        assert_eq!(roots.len(), 1, "{host}");
        let root = host_root(host);
        assert_eq!(roots[0]["root"].as_str(), Some(root), "{host}");
        assert_eq!(roots[0]["hosts"], json!([host]), "{host}");

        for skill in SKILLS {
            for file in FILES {
                let path = target(project.path(), root, skill, file);
                let bytes = fs::read(&path).expect("installed file");
                assert_eq!(bytes, bundled(skill, file), "{host} {skill} {file}");
                let recorded =
                    &manifest(project.path())["roots"][0]["skills"][skill]["files"][file];
                assert_eq!(
                    recorded.as_str(),
                    Some(digest(&bytes).as_str()),
                    "{host} {skill} {file}"
                );
            }
        }

        // The host root holds exactly the four managed files.
        let mut files: Vec<String> = snapshot(&project.path().join(root))
            .keys()
            .filter(|path| !path.ends_with('/'))
            .cloned()
            .collect();
        files.sort();
        let mut expected: Vec<String> = SKILLS
            .iter()
            .flat_map(|skill| FILES.iter().map(move |file| format!("{skill}/{file}")))
            .collect();
        expected.sort();
        assert_eq!(files, expected, "{host}");

        // No other host root was created.
        for other in ROOTS {
            if other != root {
                assert!(!project.path().join(other).exists(), "{host} wrote {other}");
            }
        }
    }
}

#[test]
fn plan_on_an_empty_project_writes_nothing() {
    let project = TempDir::new().expect("temp project");
    fs::write(project.path().join("README.md"), "user file").expect("sentinel");
    let before = snapshot(project.path());

    let data = success(&run(project.path(), &["plan", "--host", "all", "--json"]));

    assert_eq!(snapshot(project.path()), before, "plan changed the tree");
    assert!(
        !project.path().join(".postquay").exists(),
        "plan created .postquay"
    );
    let roots = data["roots"].as_array().expect("roots");
    assert_eq!(roots.len(), ROOTS.len());
    for root in roots {
        assert_eq!(root["state"].as_str(), Some("absent"));
        for skill in root["skills"].as_array().expect("skills") {
            for file in skill["files"].as_array().expect("files") {
                assert_eq!(file["state"].as_str(), Some("missing"));
                assert!(file["installed_digest"].is_null());
                assert!(file.get("diff").is_none());
            }
        }
    }
    let summary = &data["summary"];
    assert_eq!(summary["missing"].as_u64(), Some(20));
    assert_eq!(summary["unchanged"].as_u64(), Some(0));
    assert_eq!(summary["update_available"].as_u64(), Some(0));
    assert_eq!(summary["modified"].as_u64(), Some(0));
    assert_eq!(summary["unmanaged"].as_u64(), Some(0));
    let expected = format!(
        "{}+{}",
        env!("CARGO_PKG_VERSION"),
        &data["digest"].as_str().expect("digest")[..12]
    );
    assert_eq!(data["version"].as_str(), Some(expected.as_str()));
}

#[test]
fn a_second_install_reports_unchanged_and_rewrites_nothing() {
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));

    let paths = managed_paths(project.path(), ".agents/skills");
    let times: Vec<_> = paths.iter().map(|path| modified(path)).collect();
    let manifest_bytes = fs::read(project.path().join(".postquay/skills.json")).expect("manifest");

    let data = success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));

    assert_eq!(data["state"].as_str(), Some("unchanged"));
    for (path, time) in paths.iter().zip(times) {
        assert_eq!(modified(path), time, "{} was rewritten", path.display());
    }
    assert_eq!(
        fs::read(project.path().join(".postquay/skills.json")).expect("manifest"),
        manifest_bytes
    );
    for root in data["roots"].as_array().expect("roots") {
        for skill in root["skills"].as_array().expect("skills") {
            for file in skill["files"].as_array().expect("files") {
                assert_eq!(file["action"].as_str(), Some("unchanged"));
            }
        }
    }
}

#[test]
fn a_shared_root_registers_once_without_a_duplicate_copy() {
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    let times: Vec<_> = managed_paths(project.path(), ".agents/skills")
        .iter()
        .map(|path| modified(path))
        .collect();

    let data = success(&run(
        project.path(),
        &["install", "--host", "antigravity", "--json"],
    ));

    assert_eq!(data["state"].as_str(), Some("unchanged"));
    let manifest = manifest(project.path());
    let roots = manifest["roots"].as_array().expect("roots");
    assert_eq!(roots.len(), 1, "one entry per distinct root");
    assert_eq!(roots[0]["hosts"], json!(["antigravity", "codex"]));
    let times_after: Vec<_> = managed_paths(project.path(), ".agents/skills")
        .iter()
        .map(|path| modified(path))
        .collect();
    assert_eq!(times, times_after, "the shared copy was rewritten");

    let data = success(&run(project.path(), &["plan", "--host", "all", "--json"]));
    let agents = data["roots"]
        .as_array()
        .expect("roots")
        .iter()
        .find(|root| root["root"] == ".agents/skills")
        .expect("agents root");
    assert_eq!(agents["state"].as_str(), Some("installed"));
    assert_eq!(agents["hosts"], json!(["antigravity", "codex"]));
}

#[test]
fn unrelated_files_are_never_touched() {
    let project = TempDir::new().expect("temp project");
    fs::create_dir_all(project.path().join(".agents/skills/other")).expect("other dir");
    fs::write(
        project.path().join(".agents/skills/other/SKILL.md"),
        "another skill",
    )
    .expect("other file");
    fs::create_dir_all(project.path().join(".claude/skills")).expect("claude dir");
    fs::write(
        project.path().join(".claude/skills/lld-discipline.md"),
        "workflow note",
    )
    .expect("workflow file");

    success(&run(
        project.path(),
        &["install", "--host", "all", "--json"],
    ));
    success(&run(project.path(), &["update", "--host", "all", "--json"]));
    success(&run(
        project.path(),
        &["uninstall", "--host", "all", "--json"],
    ));

    assert_eq!(
        fs::read_to_string(project.path().join(".agents/skills/other/SKILL.md")).unwrap(),
        "another skill"
    );
    assert_eq!(
        fs::read_to_string(project.path().join(".claude/skills/lld-discipline.md")).unwrap(),
        "workflow note"
    );
    assert!(project.path().join(".agents/skills").is_dir());
    assert!(project.path().join(".claude/skills").is_dir());
    assert!(!project.path().join(".postquay/skills.json").exists());
}

#[test]
fn an_edited_file_blocks_update_and_is_preserved_on_uninstall() {
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    let edited = target(project.path(), ".agents/skills", "postquay", "SKILL.md");
    fs::write(&edited, "user edit\n").expect("user edit");
    let before = snapshot(project.path());
    let manifest_before = fs::read(project.path().join(".postquay/skills.json")).expect("manifest");

    let output = run(project.path(), &["update", "--host", "codex", "--json"]);
    let value = failure(&output, 6, "skill_conflict");
    assert_eq!(
        value["error"]["details"]["paths"],
        json!([".agents/skills/postquay/SKILL.md"])
    );
    assert_eq!(snapshot(project.path()), before, "a refused update wrote");
    assert_eq!(
        fs::read(project.path().join(".postquay/skills.json")).expect("manifest"),
        manifest_before
    );

    // `plan` shows the bounded diff for the edited managed file.
    let data = success(&run(project.path(), &["plan", "--host", "codex", "--json"]));
    let skill = data["roots"][0]["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .find(|skill| skill["skill"] == "postquay")
        .expect("postquay skill");
    let file = &skill["files"][0];
    assert_eq!(file["state"].as_str(), Some("modified"));
    let diff = file["diff"].as_str().expect("a modified file has a diff");
    assert!(diff.contains("-user edit"));
    assert!(diff.len() <= 16 * 1024);

    // A project from somebody else cannot steer the terminal through it.
    let steering = "\u{9b}2J\u{202e}reversed\u{7f}\n";
    let before = fs::read(&edited).expect("skill");
    fs::write(&edited, [steering.as_bytes(), &before].concat()).expect("edit");
    let output = run(project.path(), &["plan", "--host", "codex", "--json"]);
    let printed = String::from_utf8(output.stdout.clone()).expect("text");
    assert!(!printed.contains(['\u{9b}', '\u{202e}', '\u{7f}']));
    assert!(success(&output).to_string().contains(steering.trim_end()));
    fs::write(&edited, before).expect("as before");

    // `--force` overwrites the edit and adopts the bundled bytes.
    let data = success(&run(
        project.path(),
        &["update", "--host", "codex", "--force", "--json"],
    ));
    assert_eq!(data["state"].as_str(), Some("updated"));
    assert_eq!(
        data["overwritten"],
        json!([".agents/skills/postquay/SKILL.md"])
    );
    assert_eq!(fs::read(&edited).unwrap(), bundled("postquay", "SKILL.md"));

    // A second edit is preserved on uninstall while the other files go.
    fs::write(&edited, "second edit\n").expect("second edit");
    let data = success(&run(
        project.path(),
        &["uninstall", "--host", "codex", "--json"],
    ));
    assert_eq!(data["state"].as_str(), Some("partial"));
    assert_eq!(
        data["preserved"],
        json!([{"path": ".agents/skills/postquay/SKILL.md", "reason": "modified"}])
    );
    assert_eq!(fs::read_to_string(&edited).unwrap(), "second edit\n");
    assert!(
        !target(
            project.path(),
            ".agents/skills",
            "postquay",
            "agents/openai.yaml"
        )
        .exists()
    );
    assert!(
        !project
            .path()
            .join(".agents/skills/postquay-coordinator")
            .exists()
    );
    assert!(project.path().join(".agents/skills").is_dir());
    assert!(!project.path().join(".postquay/skills.json").exists());
}

#[test]
fn an_unmanaged_target_is_never_overwritten_without_force() {
    let project = TempDir::new().expect("temp project");
    let unmanaged = target(project.path(), ".agents/skills", "postquay", "SKILL.md");
    fs::create_dir_all(unmanaged.parent().expect("parent")).expect("skill dir");
    fs::write(&unmanaged, "hand-written skill\n").expect("unmanaged file");
    let before = snapshot(project.path());

    let output = run(project.path(), &["install", "--host", "codex", "--json"]);
    let value = failure(&output, 6, "skill_conflict");
    assert_eq!(
        value["error"]["details"]["paths"],
        json!([".agents/skills/postquay/SKILL.md"])
    );
    assert_eq!(snapshot(project.path()), before);
    assert!(!project.path().join(".postquay/skills.json").exists());

    let data = success(&run(
        project.path(),
        &["install", "--host", "codex", "--force", "--json"],
    ));
    assert_eq!(data["state"].as_str(), Some("installed"));
    assert_eq!(
        fs::read(&unmanaged).unwrap(),
        bundled("postquay", "SKILL.md")
    );
    assert_eq!(
        manifest(project.path())["roots"][0]["skills"]["postquay"]["files"]["SKILL.md"].as_str(),
        Some(digest(&bundled("postquay", "SKILL.md")).as_str())
    );
}

#[cfg(unix)]
#[test]
fn symlinked_roots_and_targets_are_refused_before_any_write() {
    let project = TempDir::new().expect("temp project");
    let outside = TempDir::new().expect("outside dir");
    fs::write(outside.path().join("keep.txt"), "outside").expect("sentinel");
    std::os::unix::fs::symlink(outside.path(), project.path().join(".agents")).expect("symlink");

    let output = run(project.path(), &["install", "--host", "codex", "--json"]);
    failure(&output, 2, "invalid_project");
    assert!(
        !project.path().join(".postquay").exists(),
        "a refused install created state"
    );
    assert_eq!(
        fs::read_to_string(outside.path().join("keep.txt")).unwrap(),
        "outside"
    );
    assert_eq!(snapshot(outside.path()).len(), 1);

    let output = run(project.path(), &["plan", "--host", "codex", "--json"]);
    failure(&output, 2, "invalid_project");

    // A symlinked target file is refused by every command.
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    let outside_file = TempDir::new().expect("outside file");
    fs::write(outside_file.path().join("secret.md"), "outside target").expect("outside file");
    let edited = target(project.path(), ".agents/skills", "postquay", "SKILL.md");
    fs::remove_file(&edited).expect("remove managed file");
    std::os::unix::fs::symlink(outside_file.path().join("secret.md"), &edited).expect("symlink");
    for command in ["plan", "install", "update", "uninstall"] {
        let output = run(project.path(), &[command, "--host", "codex", "--json"]);
        failure(&output, 2, "invalid_project");
    }
    assert_eq!(
        fs::read_to_string(outside_file.path().join("secret.md")).unwrap(),
        "outside target"
    );
}

#[test]
fn missing_escaped_or_non_directory_projects_are_refused() {
    let project = TempDir::new().expect("temp project");
    for args in [
        vec!["plan", "--project", "..", "--json"],
        vec!["plan", "--project", "", "--json"],
    ] {
        let home = scratch::dir(format!("pq-skills-home-{}", uuid::Uuid::new_v4()));
        let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
            .arg("skills")
            .args(&args)
            .current_dir(project.path())
            .env("POSTQUAY_HOME", home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run postquay");
        failure(&output, 2, "invalid_project");
    }

    // The default project is the current directory; an empty one has no host
    // root to plan for.
    let output = run(project.path(), &["plan", "--json"]);
    failure(&output, 2, "host_required");
    assert!(!project.path().join(".postquay").exists());

    let missing = project.path().join("missing");
    let output = run(&missing, &["plan", "--json"]);
    failure(&output, 2, "invalid_project");

    let file = project.path().join("file.txt");
    fs::write(&file, "not a directory").expect("file");
    let output = run(&file, &["plan", "--json"]);
    failure(&output, 2, "invalid_project");
}

#[test]
fn a_missing_or_corrupt_manifest_makes_update_and_uninstall_unmanaged() {
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    let manifest_path = project.path().join(".postquay/skills.json");

    fs::remove_file(&manifest_path).expect("remove manifest");
    let before = snapshot(project.path());
    for command in ["update", "uninstall"] {
        let output = run(project.path(), &[command, "--host", "codex", "--json"]);
        failure(&output, 2, "skill_unmanaged");
        assert_eq!(snapshot(project.path()), before, "{command} wrote");
    }

    fs::write(&manifest_path, "{\"version\":1").expect("corrupt manifest");
    let before = snapshot(project.path());
    for command in ["update", "uninstall"] {
        let output = run(project.path(), &[command, "--host", "codex", "--json"]);
        failure(&output, 2, "skill_unmanaged");
        assert_eq!(snapshot(project.path()), before, "{command} wrote");
    }

    // Install refuses to adopt the files without --force, then repairs the
    // manifest with it.
    let output = run(project.path(), &["install", "--host", "codex", "--json"]);
    failure(&output, 6, "skill_conflict");
    let data = success(&run(
        project.path(),
        &["install", "--host", "codex", "--force", "--json"],
    ));
    assert_eq!(data["state"].as_str(), Some("installed"));
    assert!(manifest(project.path())["roots"].is_array());
}

#[test]
fn plan_reports_a_partial_root_and_install_repairs_a_missing_file() {
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    fs::remove_file(target(
        project.path(),
        ".agents/skills",
        "postquay-coordinator",
        "agents/openai.yaml",
    ))
    .expect("remove one managed file");

    let data = success(&run(project.path(), &["plan", "--host", "codex", "--json"]));
    assert_eq!(data["roots"][0]["state"].as_str(), Some("partial"));
    assert_eq!(data["summary"]["missing"].as_u64(), Some(1));
    let skill = data["roots"][0]["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .find(|skill| skill["skill"] == "postquay-coordinator")
        .expect("coordinator skill");
    assert_eq!(skill["files"][1]["state"].as_str(), Some("missing"));
    assert!(skill["files"][1]["installed_digest"].is_string());

    let data = success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    assert_eq!(data["state"].as_str(), Some("installed"));
    assert_eq!(
        fs::read(target(
            project.path(),
            ".agents/skills",
            "postquay-coordinator",
            "agents/openai.yaml"
        ))
        .unwrap(),
        bundled("postquay-coordinator", "agents/openai.yaml")
    );
}

#[test]
fn a_crash_between_renames_is_reported_and_completed() {
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    // Simulate a crash that wrote the bundled bytes but not the manifest
    // digest: the file is at the target bytes while the manifest is stale.
    let manifest_path = project.path().join(".postquay/skills.json");
    let mut edited: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    edited["roots"][0]["skills"]["postquay"]["files"]["SKILL.md"] = json!("0".repeat(64));
    fs::write(&manifest_path, serde_json::to_vec_pretty(&edited).unwrap()).expect("manifest");

    let data = success(&run(project.path(), &["plan", "--host", "codex", "--json"]));
    let skill = data["roots"][0]["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .find(|skill| skill["skill"] == "postquay")
        .expect("postquay skill");
    assert_eq!(
        skill["files"][0]["state"].as_str(),
        Some("update_available")
    );
    assert!(
        skill["files"][0].get("diff").is_none(),
        "identical bytes have no diff"
    );

    let data = success(&run(
        project.path(),
        &["update", "--host", "codex", "--json"],
    ));
    assert_eq!(data["state"].as_str(), Some("updated"));
    assert_eq!(data["updated"], json!([".agents/skills/postquay/SKILL.md"]));
    assert_eq!(
        manifest(project.path())["roots"][0]["skills"]["postquay"]["files"]["SKILL.md"].as_str(),
        Some(digest(&bundled("postquay", "SKILL.md")).as_str())
    );
}

#[test]
fn a_stale_temp_file_is_cleaned_by_the_next_install() {
    let project = TempDir::new().expect("temp project");
    let skill_dir = project.path().join(".agents/skills/postquay");
    fs::create_dir_all(&skill_dir).expect("skill dir");
    let stale = skill_dir.join(".postquay-tmp-SKILL.md-deadbeef");
    fs::write(&stale, "left by a crash").expect("stale temp");
    let state_dir = project.path().join(".postquay");
    fs::create_dir_all(&state_dir).expect("state dir");
    let stale_manifest = state_dir.join(".postquay-tmp-skills.json-deadbeef");
    fs::write(&stale_manifest, "left by a crash").expect("stale manifest temp");

    let data = success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    assert_eq!(data["state"].as_str(), Some("installed"));
    assert!(!stale.exists(), "the stale temp file was left behind");
    assert!(
        !stale_manifest.exists(),
        "the stale manifest temp file was left behind"
    );
}

#[test]
fn update_leaves_an_unmanaged_file_alone_and_reports_it() {
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    // Drop one file from the manifest so the copy on disk is unmanaged.
    let manifest_path = project.path().join(".postquay/skills.json");
    let mut edited: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    edited["roots"][0]["skills"]["postquay"]["files"]
        .as_object_mut()
        .unwrap()
        .remove("agents/openai.yaml");
    fs::write(&manifest_path, serde_json::to_vec_pretty(&edited).unwrap()).expect("manifest");
    let unmanaged = target(
        project.path(),
        ".agents/skills",
        "postquay",
        "agents/openai.yaml",
    );
    let bytes = fs::read(&unmanaged).unwrap();

    let data = success(&run(
        project.path(),
        &["update", "--host", "codex", "--json"],
    ));
    assert_eq!(data["state"].as_str(), Some("unchanged"));
    assert_eq!(
        data["unmanaged"],
        json!([".agents/skills/postquay/agents/openai.yaml"])
    );
    assert_eq!(fs::read(&unmanaged).unwrap(), bytes);
}

#[test]
fn uninstall_keeps_a_shared_root_while_another_host_is_registered() {
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    success(&run(
        project.path(),
        &["install", "--host", "antigravity", "--json"],
    ));

    let data = success(&run(
        project.path(),
        &["uninstall", "--host", "codex", "--json"],
    ));
    assert_eq!(data["state"].as_str(), Some("uninstalled"));
    assert_eq!(data["removed"], json!([]));
    assert_eq!(
        manifest(project.path())["roots"][0]["hosts"],
        json!(["antigravity"])
    );
    assert_eq!(
        fs::read(target(
            project.path(),
            ".agents/skills",
            "postquay",
            "SKILL.md"
        ))
        .unwrap(),
        bundled("postquay", "SKILL.md")
    );

    let data = success(&run(
        project.path(),
        &["uninstall", "--host", "antigravity", "--json"],
    ));
    assert_eq!(data["removed"].as_array().unwrap().len(), 4);
    assert!(!project.path().join(".agents/skills/postquay").exists());
    assert!(project.path().join(".agents/skills").is_dir());
    assert!(!project.path().join(".postquay/skills.json").exists());
}

#[test]
fn unknown_hosts_and_missing_hosts_are_refused() {
    let project = TempDir::new().expect("temp project");
    let output = run(project.path(), &["install", "--host", "cursor", "--json"]);
    failure(&output, 2, "unsupported_host");
    assert!(!project.path().join(".agents").exists());

    let output = run(project.path(), &["install", "--json"]);
    failure(&output, 2, "host_required");

    let output = run(project.path(), &["update", "--json"]);
    failure(&output, 2, "skill_unmanaged");
    let output = run(project.path(), &["uninstall", "--json"]);
    failure(&output, 2, "skill_unmanaged");
}

#[test]
fn install_without_a_host_uses_the_roots_already_present() {
    let project = TempDir::new().expect("temp project");
    fs::create_dir_all(project.path().join(".claude/skills")).expect("claude root");

    let data = success(&run(project.path(), &["install", "--json"]));
    assert_eq!(data["roots"].as_array().unwrap().len(), 1);
    assert_eq!(data["roots"][0]["root"].as_str(), Some(".claude/skills"));
    assert_eq!(data["roots"][0]["hosts"], json!(["claude-code"]));
    assert!(!project.path().join(".agents").exists());
    assert!(!project.path().join(".omp").exists());
}

#[test]
fn mutation_outputs_carry_paths_and_digests_but_no_skill_content() {
    let project = TempDir::new().expect("temp project");
    fs::create_dir_all(project.path().join(".agents/skills/other")).expect("other dir");
    fs::write(
        project.path().join(".agents/skills/other/SKILL.md"),
        "UNRELATED-USER-CONTENT",
    )
    .expect("unrelated file");
    let install = success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    let text = serde_json::to_string(&install).unwrap();
    assert!(!text.contains("UNRELATED-USER-CONTENT"));
    assert!(!text.contains("Use only an operator-provisioned Postquay CLI"));
    assert!(text.contains(".agents/skills/postquay/SKILL.md"));
    assert!(text.contains(&digest(&bundled("postquay", "SKILL.md"))));
    assert!(
        !text.contains(&project.path().join(".agents").display().to_string()),
        "an absolute target path leaked"
    );

    fs::write(
        target(project.path(), ".agents/skills", "postquay", "SKILL.md"),
        "TOP-SECRET-USER-EDIT",
    )
    .expect("edit");
    let output = run(project.path(), &["update", "--host", "codex", "--json"]);
    failure(&output, 6, "skill_conflict");
    let stdout = String::from_utf8(output.stdout).expect("stdout");
    assert!(!stdout.contains("TOP-SECRET-USER-EDIT"));
    assert!(!stdout.contains(&project.path().join(".agents").display().to_string()));
}

#[cfg(unix)]
#[test]
fn manifest_and_skill_files_are_owner_only_on_unix() {
    use std::os::unix::fs::PermissionsExt;
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    let manifest = project.path().join(".postquay/skills.json");
    assert_eq!(
        fs::metadata(&manifest).unwrap().permissions().mode() & 0o777,
        0o600
    );
    for skill in SKILLS {
        for file in FILES {
            let path = target(project.path(), ".agents/skills", skill, file);
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}

#[test]
fn concurrent_installs_keep_both_roots() {
    let project = TempDir::new().expect("temp project");
    let home = scratch::dir(format!("pq-skills-home-{}", uuid::Uuid::new_v4()));
    let spawn = |host: &str| {
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["skills", "install", "--host", host, "--json"])
            .arg("--project")
            .arg(project.path())
            .env("POSTQUAY_HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn a concurrent install")
    };
    let first = spawn("codex");
    let second = spawn("claude-code");
    let first = first.wait_with_output().expect("first install");
    let second = second.wait_with_output().expect("second install");
    success(&first);
    success(&second);

    let manifest = manifest(project.path());
    let roots: Vec<&str> = manifest["roots"]
        .as_array()
        .expect("roots")
        .iter()
        .map(|entry| entry["root"].as_str().expect("root"))
        .collect();
    assert!(roots.contains(&".agents/skills"), "{roots:?}");
    assert!(roots.contains(&".claude/skills"), "{roots:?}");
    for root in ROOTS {
        if roots.contains(&root) {
            for skill in SKILLS {
                for file in FILES {
                    assert!(target(project.path(), root, skill, file).is_file());
                }
            }
        }
    }
}

/// Another install can hold the project for seconds on a busy computer.
#[test]
fn an_install_waits_for_another_one_to_finish() {
    let project = TempDir::new().expect("temp project");
    let state = project.path().join(".postquay");
    fs::create_dir(&state).expect("state folder");
    let held = fs::File::create(state.join("skills.lock")).expect("lock file");
    held.lock().expect("lock");
    // It has begun to write but has not listed its files yet.
    let skill = target(project.path(), ".agents/skills", SKILLS[0], FILES[0]);
    fs::create_dir_all(skill.parent().expect("folder")).expect("skill folder");
    fs::write(&skill, "half").expect("skill");
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        fs::remove_file(skill).expect("remove");
        drop(held);
    });
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    release.join().expect("release");
}

#[cfg(target_os = "linux")]
#[test]
fn skills_are_refused_inside_an_approved_session() {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;

    let project = TempDir::new().expect("temp project");
    let fd = unsafe {
        libc::memfd_create(
            c"postquay-skills-test".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    assert!(fd >= 0, "memfd_create failed");
    let mut handle = unsafe { std::fs::File::from_raw_fd(fd) };
    writeln!(handle, "postquay-session-v1:{}", "a".repeat(64)).expect("write capability");
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    assert!(unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } >= 0);
    let raw = handle.as_raw_fd();

    let home = scratch::dir(format!("pq-skills-home-{}", uuid::Uuid::new_v4()));
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command
        .args(["skills", "install", "--host", "codex", "--json"])
        .arg("--project")
        .arg(project.path())
        .env("POSTQUAY_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(raw, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command.output().expect("run postquay");
    failure(&output, 5, "operator_forbidden");
    assert!(!project.path().join(".agents").exists());
    assert!(!project.path().join(".postquay").exists());
}

#[test]
fn install_host_all_writes_every_distinct_root() {
    let project = TempDir::new().expect("temp project");
    let data = success(&run(
        project.path(),
        &["install", "--host", "all", "--json"],
    ));
    assert_eq!(data["state"].as_str(), Some("installed"));
    let roots: Vec<&str> = data["roots"]
        .as_array()
        .expect("roots")
        .iter()
        .map(|root| root["root"].as_str().expect("root"))
        .collect();
    assert_eq!(roots, ROOTS);
    assert_eq!(
        data["roots"][0]["hosts"],
        json!(["antigravity", "codex", "opencode"])
    );
    assert_eq!(data["roots"][1]["hosts"], json!(["claude-code"]));
    assert_eq!(data["roots"][2]["hosts"], json!(["grok"]));
    assert_eq!(data["roots"][3]["hosts"], json!(["omp"]));
    assert_eq!(data["roots"][4]["hosts"], json!(["pi"]));
    for root in ROOTS {
        for skill in SKILLS {
            for file in FILES {
                assert!(target(project.path(), root, skill, file).is_file());
            }
        }
    }
    assert!(
        !project.path().join(".opencode/skills").exists(),
        "opencode uses the shared .agents/skills copy"
    );
}

#[test]
fn update_rewrites_a_managed_file_whose_bundled_digest_changed() {
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    let target_path = target(project.path(), ".agents/skills", "postquay", "SKILL.md");
    let previous = b"old bundled skill text\nline two\n";
    fs::write(&target_path, previous).expect("previous bundled bytes");
    let manifest_path = project.path().join(".postquay/skills.json");
    let mut edited: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    edited["roots"][0]["skills"]["postquay"]["files"]["SKILL.md"] = json!(digest(previous));
    fs::write(&manifest_path, serde_json::to_vec_pretty(&edited).unwrap()).expect("manifest");

    let data = success(&run(project.path(), &["plan", "--host", "codex", "--json"]));
    let skill = data["roots"][0]["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .find(|skill| skill["skill"] == "postquay")
        .expect("postquay skill");
    assert_eq!(
        skill["files"][0]["state"].as_str(),
        Some("update_available")
    );
    let diff = skill["files"][0]["diff"].as_str().expect("a diff");
    assert!(diff.contains("-old bundled skill text"));
    assert!(diff.contains("+---"));

    let data = success(&run(
        project.path(),
        &["update", "--host", "codex", "--json"],
    ));
    assert_eq!(data["state"].as_str(), Some("updated"));
    assert_eq!(data["updated"], json!([".agents/skills/postquay/SKILL.md"]));
    assert_eq!(
        fs::read(&target_path).unwrap(),
        bundled("postquay", "SKILL.md")
    );
    assert_eq!(
        manifest(project.path())["roots"][0]["skills"]["postquay"]["files"]["SKILL.md"].as_str(),
        Some(digest(&bundled("postquay", "SKILL.md")).as_str())
    );
}

#[test]
fn update_and_uninstall_leave_another_programs_folder_alone() {
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    let other = project.path().join(".claude/skills/other/SKILL.md");
    fs::create_dir_all(other.parent().expect("parent")).expect("folder");
    fs::write(&other, "someone else's\n").expect("file");
    let updated = success(&run(project.path(), &["update", "--json"]));
    assert_eq!(updated["state"].as_str(), Some("unchanged"));
    let removed = success(&run(project.path(), &["uninstall", "--json"]));
    assert_eq!(removed["state"].as_str(), Some("uninstalled"));
    assert_eq!(fs::read_to_string(&other).unwrap(), "someone else's\n");
}

/// Another host may keep its skills somewhere else, behind a link.
#[cfg(unix)]
#[test]
fn update_and_uninstall_do_not_look_at_folders_that_are_not_ours() {
    let project = TempDir::new().expect("temp project");
    let elsewhere = TempDir::new().expect("other folder");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    fs::create_dir(project.path().join(".claude")).expect("folder");
    std::os::unix::fs::symlink(elsewhere.path(), project.path().join(".claude/skills"))
        .expect("link");
    success(&run(project.path(), &["update", "--json"]));
    success(&run(project.path(), &["uninstall", "--json"]));
}

/// A first install that stopped halfway goes on when it is run again.
#[cfg(unix)]
#[test]
fn an_interrupted_first_install_can_be_repeated() {
    use std::os::unix::fs::PermissionsExt;
    let project = TempDir::new().expect("temp project");
    // The second skill cannot be written.
    let blocked = project.path().join(".agents/skills/postquay-coordinator");
    fs::create_dir_all(&blocked).expect("folder");
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o500)).expect("mode");
    let install = ["install", "--host", "codex", "--json"];
    failure(&run(project.path(), &install), 2, "write_failed");
    let first = project.path().join(".agents/skills/postquay/SKILL.md");
    assert!(first.exists(), "it had begun");
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).expect("mode");
    let done = success(&run(project.path(), &install));
    assert_eq!(done["state"].as_str(), Some("installed"));
}

#[test]
fn a_non_directory_component_is_refused_before_any_write() {
    let project = TempDir::new().expect("temp project");
    fs::write(project.path().join(".agents"), "not a directory").expect("regular file");
    for command in ["plan", "install"] {
        let output = run(project.path(), &[command, "--host", "codex", "--json"]);
        failure(&output, 2, "invalid_project");
    }
    assert!(!project.path().join(".postquay").exists());
    assert_eq!(
        fs::read_to_string(project.path().join(".agents")).unwrap(),
        "not a directory"
    );
}

#[test]
fn update_with_host_all_refuses_a_root_without_a_manifest_entry() {
    let project = TempDir::new().expect("temp project");
    success(&run(
        project.path(),
        &["install", "--host", "codex", "--json"],
    ));
    fs::create_dir_all(project.path().join(".claude/skills")).expect("claude root");
    let output = run(project.path(), &["update", "--host", "all", "--json"]);
    failure(&output, 2, "skill_unmanaged");
}
