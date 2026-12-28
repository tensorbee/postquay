//! Run a command as somebody at a terminal would. Unix only.
#![allow(dead_code)] // Shared test support; each integration target uses a subset.

use std::io::Write;
use std::os::fd::FromRawFd;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// The answer of a command that has a terminal to ask a question at. One that
/// does wait for an answer fails the test.
pub fn at_a_terminal(command: &mut Command) -> Output {
    run(command, None)
}

/// The same with somebody who types `keys`. The questions are not in the answer.
pub fn typing(command: &mut Command, keys: &str) -> Output {
    run(command, Some(keys))
}

fn run(command: &mut Command, keys: Option<&str>) -> Output {
    let (mut master, mut slave) = (0, 0);
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "openpty");
    let mut master = unsafe { std::fs::File::from_raw_fd(master) };
    let slave = unsafe { std::fs::File::from_raw_fd(slave) };
    let mut stderr = Stdio::piped();
    if let Some(keys) = keys {
        stderr = slave.try_clone().expect("terminal").into();
        master.write_all(keys.as_bytes()).expect("type");
    }
    let mut child = command
        .stdin(slave)
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .expect("spawn");
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait().expect("wait").is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("still waiting for an answer: {command:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("output")
}
