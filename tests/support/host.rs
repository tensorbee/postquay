//! POSIX shell host drivers for the F-052 five-host pilot (test-only).
//!
//! A driver is a fixed POSIX shell script written into the disposable project
//! and launched through `postquay session launch --binding UUID -- /bin/sh
//! driver.sh`, so it inherits the sealed capability on file descriptor 3
//! exactly as a real host does. Each invocation prints one JSON line holding
//! `{step, exit, envelope}` on stdout. No real coding host, model credit or
//! credential is involved (S9-O1); every message is synthetic.
//!
//! The script is gated to Unix because it runs `/bin/sh`; the Linux exit
//! demonstration is the only consumer.

#![allow(dead_code)] // Shared test support; each integration target uses a subset.

use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const DRIVER_NAME: &str = "host-driver.sh";

/// A fixed shell driver written into one disposable binding root.
pub struct Driver {
    pub path: PathBuf,
}

impl Driver {
    /// Write the driver. Every step is a fixed argv; no message text or
    /// message-derived argument ever reaches a shell (S9-R5, S9-R8).
    pub fn write(directory: &Path, postquay: &Path) -> Self {
        let path = directory.join(DRIVER_NAME);
        let script = format!(
            r#"#!/bin/sh
# F-052 synthetic host driver: one JSON line per invocation.
set -u
PQ='{pq}'
STEP="$1"
shift
OUT=
CLAIM=
RC=0
case "$STEP" in
  context) OUT=$("$PQ" agent context --json); RC=$? ;;
  inbox) OUT=$("$PQ" agent inbox --open --limit 20 --json); RC=$? ;;
  send|ask) OUT=$("$PQ" agent send --stdin --json); RC=$? ;;
  receipt) OUT=$("$PQ" agent receipt "${{1:-}}" --json); RC=$? ;;
  claim) OUT=$("$PQ" agent claim "${{1:-}}" --json); RC=$? ;;
  reply) CLAIM=$("$PQ" agent claim "${{1:-}}" --json); CR=$?; OUT=$("$PQ" agent reply --stdin --json); RC=$?; [ "$CR" -ne 0 ] && OUT=$CLAIM && RC=$CR ;;
  preview) OUT=$("$PQ" agent transition-preview --stdin --json); RC=$? ;;
  transition) OUT=$("$PQ" agent transition --stdin --json); RC=$? ;;
  unknown-verb) OUT=$("$PQ" agent unknown-verb --json); RC=$? ;;
  operator-stop) OUT=$("$PQ" channel stop pilot --profile pilot --json); RC=$? ;;
  history-preview) OUT=$("$PQ" history preview --channel pilot --profile pilot --scope local --older-than 90d --json); RC=$? ;;
  *) OUT='{{"version":1,"ok":false,"error":{{"code":"driver_unknown_step"}}}}'; RC=2 ;;
esac
printf '{{"step":"%s","exit":%s,"envelope":%s,"claim":%s}}\n' "$STEP" "$RC" "${{OUT:-null}}" "${{CLAIM:-null}}"
exit "$RC"
"#,
            pq = postquay.display()
        );
        fs::write(&path, script).expect("write the host driver");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                .expect("chmod the host driver");
        }
        Self { path }
    }
}

/// One driver invocation: the step, its exit status and the CLI envelope.
pub struct Step {
    pub step: String,
    pub exit: i32,
    pub envelope: Value,
    /// The claim envelope a combined `reply` step produced, if any.
    pub claim: Option<Value>,
    pub stderr: String,
}

impl Step {
    pub fn ok(&self) -> bool {
        self.envelope.get("ok").and_then(Value::as_bool) == Some(true)
    }

    pub fn data(&self) -> &Value {
        self.envelope.get("data").unwrap_or(&Value::Null)
    }

    /// The additive capability block the daemon returns beside `data`.
    pub fn context(&self) -> &Value {
        self.envelope.get("context").unwrap_or(&Value::Null)
    }

    pub fn error_code(&self) -> Option<&str> {
        self.envelope.pointer("/error/code").and_then(Value::as_str)
    }

    pub fn data_str(&self, key: &str) -> &str {
        self.data()
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_else(|| {
                panic!(
                    "{} envelope has no string data.{key}: {}",
                    self.step, self.envelope
                )
            })
    }
}

/// Launch `driver` through the approved session path for `binding` and parse
/// its one JSON line. The caller must wait for the session to exit; the helper
/// does so and asserts the reported exit matches the process status.
pub fn run_step(
    home: &Path,
    project: &Path,
    binding: &str,
    driver: &Path,
    step: &str,
    args: &[&str],
    input: Option<&[u8]>,
) -> Step {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command
        .env("POSTQUAY_HOME", home)
        .current_dir(project)
        .args(["session", "launch", "--binding", binding, "--", "/bin/sh"])
        .arg(driver)
        .arg(step)
        .args(args);
    let output = match input {
        Some(input) => {
            struct StepGuard(Option<std::process::Child>);
            impl Drop for StepGuard {
                fn drop(&mut self) {
                    if let Some(mut child) = self.0.take()
                        && child.try_wait().ok().flatten().is_none()
                    {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
            }
            let mut guard = StepGuard(Some(
                command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("spawn the host driver"),
            ));
            let mut stdin = guard
                .0
                .as_mut()
                .expect("guarded driver")
                .stdin
                .take()
                .expect("driver stdin");
            if let Err(error) = stdin.write_all(input)
                && error.kind() != std::io::ErrorKind::BrokenPipe
            {
                panic!("write driver stdin: {error}");
            }
            drop(stdin);
            guard
                .0
                .take()
                .expect("guarded driver")
                .wait_with_output()
                .expect("wait for the host driver")
        }
        None => command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run the host driver"),
    };
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_else(|| {
            panic!(
                "the {step} driver printed nothing: status={:?} stderr={stderr}",
                output.status
            )
        });
    let value: Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|error| panic!("invalid driver line {line:?}: {error} stderr={stderr}"));
    assert_eq!(
        value["step"].as_str(),
        Some(step),
        "the driver reported another step: {value} stderr={stderr}"
    );
    let exit = value["exit"]
        .as_i64()
        .unwrap_or_else(|| panic!("driver line without an exit: {value}")) as i32;
    assert_eq!(
        output.status.code(),
        Some(exit),
        "session launch exit differs from the driver: {value} stderr={stderr}"
    );
    Step {
        step: step.to_owned(),
        exit,
        envelope: value["envelope"].clone(),
        claim: value.get("claim").cloned().filter(|claim| !claim.is_null()),
        stderr,
    }
}
