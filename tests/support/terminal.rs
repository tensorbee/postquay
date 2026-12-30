//! Run a command as somebody at a terminal would. Unix only.
#![allow(dead_code)] // Shared test support; each integration target uses a subset.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
    // Drop the parent's copy of the slave FD stored inside `&mut Command` so
    // the PTY closes cleanly when the child exits.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Drain stdout, stderr (when piped) and the PTY master concurrently while
    // polling `try_wait()` so a verbose child can never deadlock on a full pipe
    // or PTY buffer (TESTB40-002).
    let stdout_pipe = child.stdout.take().expect("stdout");
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut pipe = stdout_pipe;
        let _ = pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_reader = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let done = Arc::new(AtomicBool::new(false));
    let done_master = Arc::clone(&done);
    let master_reader = std::thread::spawn(move || {
        let fd = master.as_raw_fd();
        let mut sink = [0u8; 4096];
        loop {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
            if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                match master.read(&mut sink) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
            if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                || done_master.load(Ordering::Relaxed)
            {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            done.store(true, Ordering::Relaxed);
            let _ = master_reader.join();
            panic!("still waiting for an answer: {command:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    done.store(true, Ordering::Relaxed);
    let stdout = stdout_reader.join().expect("stdout drain");
    let stderr = stderr_reader
        .map(|handle| handle.join().expect("stderr drain"))
        .unwrap_or_default();
    let _ = master_reader.join();
    Output {
        status,
        stdout,
        stderr,
    }
}
