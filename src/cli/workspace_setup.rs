//! Install project-local harness configuration for a bound workspace.

use crate::{domain::ErrorBody, ipc, skills};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) struct Harness {
    pub name: &'static str,
    pub program: &'static str,
    config: &'static str,
}

impl Harness {
    pub(super) fn launch(self) -> String {
        if self.name == "antigravity" {
            "postquay run agy acp".into()
        } else {
            format!("postquay run {}", self.program)
        }
    }
}

const HARNESSES: &[Harness] = &[
    Harness {
        name: "claude-code",
        program: "claude",
        config: ".mcp.json",
    },
    Harness {
        name: "codex",
        program: "codex",
        config: ".codex/config.toml",
    },
    Harness {
        name: "antigravity",
        program: "agy",
        config: super::antigravity_acp::CONFIG,
    },
    Harness {
        name: "opencode",
        program: "opencode",
        config: "opencode.json",
    },
    Harness {
        name: "pi",
        program: "pi",
        config: ".pi/mcp.json",
    },
    Harness {
        name: "omp",
        program: "omp",
        config: ".omp/mcp.json",
    },
    Harness {
        name: "grok",
        program: "grok",
        config: ".grok/mcp.json",
    },
];

pub(super) fn valid_harness(value: &str) -> bool {
    value == "auto" || HARNESSES.iter().any(|host| host.name == value)
}

pub(super) fn select(root: &Path, name: &str) -> Result<Harness, ErrorBody> {
    let host = if name == "auto" {
        detect(root)?
    } else {
        HARNESSES
            .iter()
            .copied()
            .find(|host| host.name == name)
            .ok_or_else(invalid_config)?
    };
    Ok(host)
}

fn detect(root: &Path) -> Result<Harness, ErrorBody> {
    let mut matches: Vec<Harness> = HARNESSES
        .iter()
        .copied()
        .filter(|host| root.join(host.config).is_file())
        .collect();
    if matches.is_empty() {
        matches = HARNESSES
            .iter()
            .copied()
            .filter(|host| super::onboard::on_path(host.program))
            .collect();
    }
    match matches.as_slice() {
        [host] => Ok(*host),
        [] => Err(ErrorBody::new(
            "harness_not_detected",
            false,
            "No supported harness was found. Set --harness to choose the project configuration.",
        )),
        _ => Err(ErrorBody::new(
            "harness_ambiguous",
            false,
            "Several supported harnesses were found. Choose one with --harness.",
        )),
    }
}

pub(super) fn install(
    root: &Path,
    host: Harness,
    binding_id: &str,
    project_role: Option<(&str, &str)>,
    lease: Option<&Value>,
) -> Result<(), ErrorBody> {
    let state_dir = skills::ensure_state_dir(root)?;
    {
        let _lock = skills::lock_manifest(&state_dir)?;
        let path = if let Some((directory, filename)) = host.config.rsplit_once('/') {
            skills::ensure_dir(root, directory)?.join(filename)
        } else {
            root.join(host.config)
        };
        ipc::refuse_reparse(&path, "project MCP configuration").map_err(|_| invalid_config())?;
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.len() > MAX_CONFIG_BYTES) {
            return Err(invalid_config());
        }
        let current = skills::read_target(&path)?;
        let binary = mcp_executable().map_err(|_| invalid_config())?;
        let binary = binary.to_str().ok_or_else(invalid_config)?;
        let text = current
            .as_deref()
            .map(std::str::from_utf8)
            .transpose()
            .map_err(|_| invalid_config())?;
        let config = if host.name == "codex" {
            codex_config(text, binary)?
        } else {
            json_config(text, binary, host.name == "opencode")?
        };
        if let Some(config) = config {
            skills::atomic_write(&path, config.as_bytes())?;
        }
    }

    skills::run(
        skills::Action::Install,
        Some(host.name),
        root.to_str(),
        false,
    )?;
    if let Some((project, role)) = project_role {
        let _lock = skills::lock_manifest(&state_dir)?;
        let path = state_dir.join("fleet-binding.json");
        ipc::refuse_reparse(&path, "project role binding").map_err(|_| invalid_config())?;
        let mut data = fleet_registration(root, host, project, role);
        let fields = data.as_object_mut().expect("fleet registration object");
        fields.remove("action");
        fields.insert("binding_id".into(), json!(binding_id));
        fields.insert("version".into(), json!(1));
        if let Some(lease) = lease {
            let epoch = lease["lease_epoch"]
                .as_i64()
                .filter(|epoch| *epoch >= 1)
                .ok_or_else(invalid_config)?;
            let restore = lease["restore_epoch"]
                .as_str()
                .filter(|id| uuid::Uuid::parse_str(id).is_ok())
                .ok_or_else(invalid_config)?;
            fields.insert("version".into(), json!(2));
            fields.insert("lease_epoch".into(), json!(epoch));
            fields.insert("restore_epoch".into(), json!(restore));
        }
        let text = serde_json::to_vec_pretty(&data).map_err(|_| invalid_config())?;
        if skills::read_target(&path)?.as_deref() != Some(text.as_slice()) {
            skills::atomic_write(&path, &text)?;
        }
    }
    Ok(())
}

pub(super) fn repository_name(root: &Path) -> String {
    let common = git(root, &["rev-parse", "--git-common-dir"]).map(|path| root.join(path));
    common
        .as_deref()
        .and_then(|path| path.canonicalize().ok())
        .and_then(|path| {
            if path.file_name()?.to_str()? == ".git" {
                path.parent()?.file_name()?.to_str().map(str::to_owned)
            } else {
                path.file_name()?.to_str().map(str::to_owned)
            }
        })
        .or_else(|| {
            root.file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "workspace".to_owned())
}

pub(super) fn fleet_registration(root: &Path, host: Harness, project: &str, role: &str) -> Value {
    json!({
        "action": "register", "project": project, "role": role,
        "harness": host.name, "repo": repository_name(root), "worktree_path": root,
        "branch": git(root, &["symbolic-ref", "--short", "-q", "HEAD"]),
        "head_sha": git(root, &["rev-parse", "--verify", "HEAD"]),
        "resume_command": host.launch(),
    })
}

pub(super) fn mcp_executable() -> std::io::Result<PathBuf> {
    match crate::self_update::managed_program() {
        Some(program) => Ok(program),
        None => std::env::current_exe(),
    }
}

pub(super) fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.len() > 4096 {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim_end().to_owned())
}

fn json_config(
    input: Option<&str>,
    binary: &str,
    opencode: bool,
) -> Result<Option<String>, ErrorBody> {
    let mut config: Map<String, Value> =
        serde_json::from_str(input.unwrap_or("{}")).map_err(|_| invalid_config())?;
    let group = if opencode { "mcp" } else { "mcpServers" };
    let servers = config.entry(group).or_insert_with(|| json!({}));
    let servers = servers.as_object_mut().ok_or_else(invalid_config)?;
    let entry = if opencode {
        json!({"type":"local", "command":[binary, "agent", "mcp"], "enabled":true})
    } else {
        json!({"command":binary, "args":["agent", "mcp"]})
    };
    if let Some(existing) = servers.get("postquay") {
        return if *existing == entry {
            Ok(None)
        } else {
            Err(conflict())
        };
    }
    servers.insert("postquay".into(), entry);
    let output = serde_json::to_string_pretty(&config).map_err(|_| invalid_config())?;
    Ok(Some(output + "\n"))
}

fn codex_config(input: Option<&str>, binary: &str) -> Result<Option<String>, ErrorBody> {
    use toml_edit::{Array, DocumentMut, Item, Table, value};

    let mut document: DocumentMut = input.unwrap_or("").parse().map_err(|_| invalid_config())?;
    let group = document
        .entry("mcp_servers")
        .or_insert(Item::Table(Table::new()));
    let servers = group.as_table_like_mut().ok_or_else(invalid_config)?;
    if let Some(existing) = servers.get("postquay") {
        let managed = existing.as_table_like().is_some_and(|table| {
            table.get("command").and_then(Item::as_str) == Some(binary)
                && table
                    .get("args")
                    .and_then(Item::as_array)
                    .is_some_and(|args| {
                        args.len() == 2
                            && args.get(0).and_then(toml_edit::Value::as_str) == Some("agent")
                            && args.get(1).and_then(toml_edit::Value::as_str) == Some("mcp")
                    })
        });
        return if managed { Ok(None) } else { Err(conflict()) };
    }
    let mut entry = Table::new();
    entry.insert("command", value(binary));
    let args: Array = ["agent", "mcp"].into_iter().collect();
    entry.insert("args", value(args));
    servers.insert("postquay", Item::Table(entry));
    Ok(Some(document.to_string()))
}

pub(super) fn configured(root: &Path, host: Harness) -> bool {
    let path = root.join(host.config);
    if std::fs::symlink_metadata(&path).map_or(true, |meta| {
        !meta.is_file() || meta.len() > MAX_CONFIG_BYTES
    }) {
        return false;
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return false;
    };
    let (Ok(content), Ok(binary)) = (std::str::from_utf8(&bytes), mcp_executable()) else {
        return false;
    };
    let Some(binary) = binary.to_str() else {
        return false;
    };
    let result = if host.name == "codex" {
        codex_config(Some(content), binary)
    } else {
        json_config(Some(content), binary, host.name == "opencode")
    };
    matches!(result, Ok(None))
}

fn invalid_config() -> ErrorBody {
    ErrorBody::new(
        "harness_config_invalid",
        false,
        "The project MCP configuration could not be read or written.",
    )
}

fn conflict() -> ErrorBody {
    ErrorBody::new(
        "harness_config_conflict",
        false,
        "The project already defines a different Postquay MCP server.",
    )
}
