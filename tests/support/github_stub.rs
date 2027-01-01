//! A local fixture for the provider's conditional PR and check-run feeds.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const TOKEN: &str = "ghp_PostquaySyntheticFixtureTokenOnly";
pub const SECRET: &str = "synthetic-webhook-signing-fixture-only";
pub const SHA: &str = "aabbccddee00112233445566778899aabbccddee";

pub struct Request {
    pub path: String,
    pub etag: Option<String>,
    pub status: u16,
    pub authorised: bool,
    pub at: Instant,
}

pub struct Stub {
    pub address: SocketAddr,
    phase: Arc<AtomicU8>,
    pub requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Stub {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let phase = Arc::new(AtomicU8::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let worker_stop = stop.clone();
        let worker_phase = phase.clone();
        let worker_requests = requests.clone();
        let thread = thread::spawn(move || {
            while !worker_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => reply(stream, &worker_phase, &worker_requests),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("loopback fixture accept: {error}"),
                }
            }
        });
        Self {
            address,
            phase,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    pub fn phase(&self, stage: u8) {
        self.phase.store(stage, Ordering::Release);
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn pull(number: u64, merged: bool) -> Value {
    json!({
        "number":number,
        "state": if merged { "closed" } else { "open" },
        "merged_at": merged.then_some("2026-12-30T00:00:00Z"),
        "head":{"sha":SHA},
        "requested_reviewers": if number == 31 && !merged {json!([{"login":"fixture-reviewer"}])} else {json!([])},
        "title":TOKEN,
        "body":SECRET,
    })
}

fn reply(mut stream: TcpStream, phase: &AtomicU8, requests: &Mutex<Vec<Request>>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut reader = BufReader::new(&stream);
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
    let mut etag = None;
    let mut authorised = false;
    for _ in 0..32 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("if-none-match") {
                etag = Some(value.trim().to_owned());
            } else if name.eq_ignore_ascii_case("authorization") {
                authorised = value.trim() == format!("Bearer {TOKEN}");
            }
        }
    }
    let phase = phase.load(Ordering::Acquire);
    let is_pull = path.contains("/pulls?");
    let is_check = path.contains("/check-runs?");
    let (status, headers, body) = if !authorised || (!is_pull && !is_check) {
        (404, String::new(), json!({}))
    } else if phase == 2 || (phase == 4 && is_check) {
        (
            429,
            "Retry-After: 4\r\n".to_owned(),
            json!({"diagnostic":TOKEN}),
        )
    } else {
        let expected = match (is_pull, phase) {
            (true, 0) => "\"00aa\"",
            (true, 1) => "\"11aa\"",
            (true, 4) => "\"44aa\"",
            (true, _) => "\"33aa\"",
            (false, 1) => "\"11bb\"",
            (false, _) => "\"33bb\"",
        };
        let headers = format!("ETag: {expected}\r\n");
        if etag.as_deref() == Some(expected) {
            (304, headers, Value::Null)
        } else {
            let body = if is_pull {
                match phase {
                    0 => json!([]),
                    1 => json!([pull(31, false)]),
                    4 => json!([pull(34, false)]),
                    _ => json!([pull(32, false), pull(31, true)]),
                }
            } else {
                json!({"check_runs":[{
                    "id":901,"head_sha":SHA,
                    "conclusion":if phase == 1 {"success"} else {"failure"},
                    "output":{"summary":SECRET},
                }]})
            };
            (200, headers, body)
        }
    };
    requests.lock().unwrap().push(Request {
        path,
        etag,
        status,
        authorised,
        at: Instant::now(),
    });
    let body = if status == 304 {
        String::new()
    } else {
        body.to_string()
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
        body.len(),
    );
}

pub fn signed(body: &str) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, SECRET.as_bytes());
    let signed = ring::hmac::sign(&key, body.as_bytes());
    signed
        .as_ref()
        .iter()
        .fold(String::from("sha256="), |mut output, byte| {
            use std::fmt::Write;
            write!(output, "{byte:02x}").unwrap();
            output
        })
}
