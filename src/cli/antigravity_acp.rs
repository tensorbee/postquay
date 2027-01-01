//! Supply the workspace's local Postquay MCP server to Antigravity ACP.

use super::{failure, no_session, service_failure};
use crate::{domain::ErrorBody, service, skills};
use serde_json::{Value, json};
use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

pub(super) const CONFIG: &str = ".postquay/antigravity-mcp.json";
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

pub(super) fn uses_adapter(program: &str, args: &[String], root: &Path) -> bool {
    Path::new(program)
        .file_stem()
        .and_then(|name| name.to_str())
        == Some("agy")
        && args.first().is_some_and(|arg| arg == "acp")
        && root.join(CONFIG).is_file()
}

pub(super) fn run(session: Option<&str>, program: &str, args: &[String]) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    let value = match service::context(session) {
        Ok(value) if value["ok"] == true => value,
        Ok(value) => return super::print_service_value(&value),
        Err(error) => return service_failure(error),
    };
    let Some(root) = value.pointer("/context/root").and_then(Value::as_str) else {
        return failure(adapter_error());
    };
    let root = Path::new(root);
    if !uses_adapter(program, args, root) {
        return failure(adapter_error());
    }
    let server = match read_server(root) {
        Ok(server) => server,
        Err(error) => return failure(error),
    };
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return failure(adapter_error()),
    };
    let input = child.stdin.take().expect("piped input");
    let root = root.to_path_buf();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let pump = std::thread::Builder::new().name("antigravity-acp-input".into());
    if pump
        .spawn(move || {
            let mut input = input;
            let result = forward(io::stdin().lock(), &mut input, &root, &server);
            let _ = sender.send(result);
            drop(input);
        })
        .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return failure(adapter_error());
    }
    match child.wait() {
        Ok(status) => {
            if let Ok(Err(_)) = receiver.try_recv() {
                eprintln!(
                    "The Antigravity ACP request could not be forwarded to the approved workspace."
                );
                return ExitCode::FAILURE;
            }
            ExitCode::from(
                status
                    .code()
                    .and_then(|code| u8::try_from(code).ok())
                    .unwrap_or(1),
            )
        }
        Err(_) => ExitCode::FAILURE,
    }
}

fn read_server(root: &Path) -> Result<Value, ErrorBody> {
    let path = root.join(CONFIG);
    for target in [root.join(".postquay"), path.clone()] {
        crate::ipc::refuse_reparse(&target, "Antigravity MCP configuration")
            .map_err(|_| adapter_error())?;
    }
    if std::fs::symlink_metadata(&path)
        .map_err(|_| adapter_error())?
        .len()
        > MAX_REQUEST_BYTES as u64
    {
        return Err(adapter_error());
    }
    let bytes = skills::read_target(&path)?.ok_or_else(adapter_error)?;
    let config: Value = serde_json::from_slice(&bytes).map_err(|_| adapter_error())?;
    let entry = config
        .pointer("/mcpServers/postquay")
        .ok_or_else(adapter_error)?;
    let current = super::workspace_setup::mcp_executable().map_err(|_| adapter_error())?;
    let binary = current.to_str().ok_or_else(adapter_error)?;
    if entry["command"] != binary || entry["args"] != json!(["agent", "mcp"]) {
        return Err(adapter_error());
    }
    Ok(json!({"name": "postquay", "command": binary, "args": ["agent", "mcp"], "env": []}))
}

fn forward(
    mut source: impl BufRead,
    mut child: impl Write,
    root: &Path,
    server: &Value,
) -> io::Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = source
            .by_ref()
            .take(MAX_REQUEST_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Ok(());
        }
        if count > MAX_REQUEST_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut message: Value = serde_json::from_slice(&line).map_err(io::Error::other)?;
        if matches!(
            message["method"].as_str(),
            Some("session/new" | "session/load" | "session/resume")
        ) {
            supply_server(&mut message, root, server)?;
            serde_json::to_writer(&mut child, &message).map_err(io::Error::other)?;
            child.write_all(b"\n")?;
        } else {
            child.write_all(&line)?;
        }
        child.flush()?;
    }
}

fn supply_server(message: &mut Value, root: &Path, server: &Value) -> io::Result<()> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let params = message["params"].as_object_mut().ok_or_else(invalid)?;
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .map(Path::new)
        .ok_or_else(invalid)?;
    if !cwd.is_absolute() || !cwd.canonicalize()?.starts_with(root) {
        return Err(invalid());
    }
    let entries = params
        .entry("mcpServers")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(invalid)?;
    let mut existing = entries.iter().filter(|entry| entry["name"] == "postquay");
    match existing.next() {
        None => entries.push(server.clone()),
        Some(supplied) if supplied == server && existing.next().is_none() => {}
        Some(_) => return Err(invalid()),
    }
    Ok(())
}

fn adapter_error() -> ErrorBody {
    ErrorBody::new(
        "antigravity_acp_unavailable",
        false,
        "Antigravity ACP needs the Postquay MCP configuration from this approved workspace.",
    )
}
