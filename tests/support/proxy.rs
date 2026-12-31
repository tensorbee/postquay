//! A test-only TCP proxy for the F-023 dropped-response acceptance case.
//!
//! It forwards every HTTP/1.1 request to the real server and relays the
//! response. On demand it drops exactly one `POST /v1/channels/{id}/messages`
//! either before forwarding the request or after the server has processed it,
//! which models a lost response on the wire. Standard library only; the proxy
//! is never part of the production binary.

#![allow(dead_code)] // Shared test support; each integration target uses a subset.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a held snapshot request stays open. The test kills the daemon
/// inside this window; the detached relay thread never blocks process exit.
const HOLD: Duration = Duration::from_secs(60);

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Drop {
    None = 0,
    Response = 1,
    Request = 2,
    Snapshot = 3,
    HoldPublish = 4,
    CutUpload = 5,
    TransitionResponse = 6,
    /// Drop the transition response, then the worker's immediate receipt
    /// lookup, so the command reports an uncertain outcome (S06 fix).
    TransitionThenReceipt = 7,
    /// Drop the next `GET /v1/operations/{id}` response.
    Receipt = 8,
    Offline = 9,
    HoldTaskUpdate = 10,
    ReviewResponse = 11,
}

/// A loopback proxy in front of a real server.
pub struct DroppingProxy {
    address: SocketAddr,
    mode: Arc<AtomicU8>,
    requests: Arc<Mutex<Vec<String>>>,
    upload_bytes: Arc<AtomicU64>,
    upload_limit: Arc<AtomicU64>,
}

impl DroppingProxy {
    /// Bind `port` on loopback and forward to `upstream`. The listener thread
    /// serves one connection per thread for the life of the process.
    pub fn start(upstream: SocketAddr, port: u16) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind the proxy listener");
        Self::from_listener(listener, upstream)
    }

    /// Use a listener the caller already bound. A harness can bind an
    /// ephemeral port, read it, and keep it held until the proxy starts, so no
    /// port is reserved and released before it is bound (S06 fix finding 7).
    pub fn from_listener(listener: TcpListener, upstream: SocketAddr) -> Self {
        let address = listener.local_addr().expect("proxy address");
        let mode = Arc::new(AtomicU8::new(Drop::None as u8));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let upload_bytes = Arc::new(AtomicU64::new(0));
        let upload_limit = Arc::new(AtomicU64::new(u64::MAX));
        let state = Arc::clone(&mode);
        let log = Arc::clone(&requests);
        let forwarded = Arc::clone(&upload_bytes);
        let limit = Arc::clone(&upload_limit);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut client) = stream else {
                    continue;
                };
                let state = Arc::clone(&state);
                let log = Arc::clone(&log);
                let forwarded = Arc::clone(&forwarded);
                let limit = Arc::clone(&limit);
                thread::spawn(move || {
                    let _ = relay(&mut client, upstream, &state, &log, &forwarded, &limit);
                });
            }
        });
        Self {
            address,
            mode,
            requests,
            upload_bytes,
            upload_limit,
        }
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Forward the next message POST and drop its response after the server
    /// has processed it.
    pub fn drop_next_response(&self) {
        self.mode.store(Drop::Response as u8, Ordering::SeqCst);
    }

    /// Forward one review request and lose its reply only after server commit.
    pub fn drop_next_review_response(&self) {
        self.mode
            .store(Drop::ReviewResponse as u8, Ordering::SeqCst);
    }

    /// Forward the next `POST .../transitions` and drop its response after the
    /// server committed the transfer, modelling a lost commit response.
    pub fn drop_next_transition_response(&self) {
        self.mode
            .store(Drop::TransitionResponse as u8, Ordering::SeqCst);
    }

    /// Drop the next transition response and the receipt lookup that follows
    /// it, so the daemon cannot settle the outcome and reports it uncertain.
    pub fn drop_next_transition_and_receipt(&self) {
        self.mode
            .store(Drop::TransitionThenReceipt as u8, Ordering::SeqCst);
    }

    /// Drop the next message POST without forwarding it.
    pub fn drop_next_request(&self) {
        self.mode.store(Drop::Request as u8, Ordering::SeqCst);
    }

    /// Hold the next snapshot page after the first page (one with
    /// `after_seq > 0`) so a test can kill the daemon mid-rebuild.
    pub fn hold_next_snapshot_after_first_page(&self) {
        self.mode.store(Drop::Snapshot as u8, Ordering::SeqCst);
    }

    /// Forward the next message POST, then hold its response open so a test
    /// can kill the daemon after the server committed but before the worker
    /// saw the answer.
    pub fn hold_next_publish_response(&self) {
        self.mode.store(Drop::HoldPublish as u8, Ordering::SeqCst);
    }

    /// The request lines the proxy has seen, oldest first.
    pub fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// Cut every upload PATCH once this many request-body bytes have been
    /// forwarded, modelling a broken link mid-transfer.
    pub fn cut_upload_after(&self, bytes: u64) {
        self.upload_bytes.store(0, Ordering::SeqCst);
        self.upload_limit.store(bytes, Ordering::SeqCst);
        self.mode.store(Drop::CutUpload as u8, Ordering::SeqCst);
    }

    pub fn upload_bytes_forwarded(&self) -> u64 {
        self.upload_bytes.load(Ordering::SeqCst)
    }

    pub fn go_offline(&self) {
        self.mode.store(Drop::Offline as u8, Ordering::SeqCst);
    }

    pub fn go_online(&self) {
        self.mode.store(Drop::None as u8, Ordering::SeqCst);
    }

    pub fn hold_task_update_response(&self) {
        self.mode
            .store(Drop::HoldTaskUpdate as u8, Ordering::SeqCst);
    }

    pub fn clear_requests(&self) {
        self.requests
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
    }
}

fn relay(
    client: &mut TcpStream,
    upstream: SocketAddr,
    mode: &AtomicU8,
    log: &Mutex<Vec<String>>,
    upload_bytes: &AtomicU64,
    upload_limit: &AtomicU64,
) -> std::io::Result<()> {
    client.set_read_timeout(Some(IO_TIMEOUT))?;
    client.set_write_timeout(Some(IO_TIMEOUT))?;
    let request = read_request(client)?;
    if request.is_empty() {
        return Ok(());
    }
    if let Some(line) = request_line(&request) {
        log.lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(line);
    }
    let is_publish = is_message_publish(&request);
    let is_transition = is_transition_apply(&request);
    let is_snapshot = is_snapshot_get(&request);
    let is_upload = is_upload_patch(&request);
    let is_receipt = is_operation_get(&request);
    let drop = mode.load(Ordering::SeqCst);
    if drop == Drop::Offline as u8 {
        let _ = client.shutdown(Shutdown::Both);
        return Ok(());
    }
    let hold_task = drop == Drop::HoldTaskUpdate as u8
        && request_line(&request).is_some_and(|line| {
            line.starts_with("POST ")
                && line.contains("/task-memory/")
                && line.contains("/updates HTTP/")
        });
    if is_receipt && drop == Drop::Receipt as u8 {
        mode.store(Drop::None as u8, Ordering::SeqCst);
        let _ = client.shutdown(Shutdown::Both);
        return Ok(());
    }
    if is_publish && drop == Drop::Request as u8 {
        mode.store(Drop::None as u8, Ordering::SeqCst);
        let _ = client.shutdown(Shutdown::Both);
        return Ok(());
    }
    if is_snapshot && drop == Drop::Snapshot as u8 && snapshot_after_seq(&request) > 0 {
        // Hold the second snapshot page; the test kills the daemon now.
        mode.store(Drop::None as u8, Ordering::SeqCst);
        thread::sleep(HOLD);
        let _ = client.shutdown(Shutdown::Both);
        return Ok(());
    }
    if is_upload && drop == Drop::CutUpload as u8 {
        let forwarded = upload_bytes.load(Ordering::SeqCst);
        let limit = upload_limit.load(Ordering::SeqCst);
        let length = content_length(&request) as u64;
        if forwarded.saturating_add(length) > limit {
            // Forward the headers and only the remaining budget, then drop the
            // connection. The server sees a truncated body and commits nothing.
            let header_end = find(&request, b"\r\n\r\n").map(|end| end + 4).unwrap_or(0);
            let budget = limit.saturating_sub(forwarded) as usize;
            let mut server = TcpStream::connect(upstream)?;
            server.write_all(&with_connection_close(&request[..header_end]))?;
            server.write_all(
                &request[header_end..header_end + budget.min(request.len() - header_end)],
            )?;
            server.flush()?;
            mode.store(Drop::None as u8, Ordering::SeqCst);
            let _ = server.shutdown(Shutdown::Both);
            let _ = client.shutdown(Shutdown::Both);
            return Ok(());
        }
        upload_bytes.fetch_add(length, Ordering::SeqCst);
    }

    let mut server = TcpStream::connect(upstream)?;
    server.set_read_timeout(Some(IO_TIMEOUT))?;
    server.set_write_timeout(Some(IO_TIMEOUT))?;
    server.write_all(&with_connection_close(&request))?;
    server.flush()?;
    let response = read_to_end(&mut server);

    if is_transition && drop == Drop::TransitionResponse as u8 {
        mode.store(Drop::None as u8, Ordering::SeqCst);
        let _ = client.shutdown(Shutdown::Both);
        return Ok(());
    }
    if is_transition && drop == Drop::TransitionThenReceipt as u8 {
        mode.store(Drop::Receipt as u8, Ordering::SeqCst);
        let _ = client.shutdown(Shutdown::Both);
        return Ok(());
    }
    if drop == Drop::ReviewResponse as u8
        && request_line(&request).is_some_and(|line| {
            line.starts_with("POST ")
                && line.contains("/v1/channels/")
                && line.contains("/reviews HTTP/")
        })
    {
        mode.store(Drop::None as u8, Ordering::SeqCst);
        let _ = client.shutdown(Shutdown::Both);
        return Ok(());
    }
    if is_publish && drop == Drop::Response as u8 {
        mode.store(Drop::None as u8, Ordering::SeqCst);
        let _ = client.shutdown(Shutdown::Both);
        return Ok(());
    }
    if hold_task || is_publish && drop == Drop::HoldPublish as u8 {
        // The server committed. Keep the client waiting so the test can kill
        // the daemon mid-send; the detached thread never blocks process exit.
        mode.store(Drop::None as u8, Ordering::SeqCst);
        thread::sleep(HOLD);
        let _ = client.shutdown(Shutdown::Both);
        return Ok(());
    }
    client.write_all(&response)?;
    client.flush()?;
    let _ = client.shutdown(Shutdown::Both);
    Ok(())
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..count]);
        if let Some(end) = find(&buffer, b"\r\n\r\n") {
            let header_end = end + 4;
            let length = content_length(&buffer[..header_end]);
            let total = header_end + length;
            while buffer.len() < total {
                let count = stream.read(&mut chunk)?;
                if count == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..count]);
            }
            break;
        }
    }
    Ok(buffer)
}

fn read_to_end(stream: &mut TcpStream) -> Vec<u8> {
    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => response.extend_from_slice(&chunk[..count]),
            Err(_) => break,
        }
    }
    response
}

fn content_length(headers: &[u8]) -> usize {
    String::from_utf8_lossy(headers)
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

fn request_line(request: &[u8]) -> Option<String> {
    let end = find(request, b"\r\n")?;
    Some(String::from_utf8_lossy(&request[..end]).into_owned())
}

fn is_message_publish(request: &[u8]) -> bool {
    let Some(line) = request_line(request) else {
        return false;
    };
    let mut parts = line.split_whitespace();
    let Some(method) = parts.next() else {
        return false;
    };
    let Some(target) = parts.next() else {
        return false;
    };
    method == "POST" && target.starts_with("/v1/channels/") && target.ends_with("/messages")
}

fn is_transition_apply(request: &[u8]) -> bool {
    let Some(line) = request_line(request) else {
        return false;
    };
    let mut parts = line.split_whitespace();
    let Some(method) = parts.next() else {
        return false;
    };
    let Some(target) = parts.next() else {
        return false;
    };
    method == "POST" && target.starts_with("/v1/channels/") && target.ends_with("/transitions")
}

fn is_upload_patch(request: &[u8]) -> bool {
    let Some(line) = request_line(request) else {
        return false;
    };
    let mut parts = line.split_whitespace();
    let Some(method) = parts.next() else {
        return false;
    };
    let Some(target) = parts.next() else {
        return false;
    };
    method == "PATCH" && target.starts_with("/v1/uploads/")
}

fn is_operation_get(request: &[u8]) -> bool {
    let Some(line) = request_line(request) else {
        return false;
    };
    let mut parts = line.split_whitespace();
    let Some(method) = parts.next() else {
        return false;
    };
    let Some(target) = parts.next() else {
        return false;
    };
    method == "GET" && target.starts_with("/v1/operations/")
}

fn is_snapshot_get(request: &[u8]) -> bool {
    let Some(line) = request_line(request) else {
        return false;
    };
    let mut parts = line.split_whitespace();
    let Some(method) = parts.next() else {
        return false;
    };
    let Some(target) = parts.next() else {
        return false;
    };
    method == "GET" && target.starts_with("/v1/channels/") && target.contains("/snapshot")
}

fn snapshot_after_seq(request: &[u8]) -> i64 {
    let Some(line) = request_line(request) else {
        return 0;
    };
    let Some(target) = line.split_whitespace().nth(1) else {
        return 0;
    };
    let Some(query) = target.split_once('?').map(|(_, query)| query) else {
        return 0;
    };
    query
        .split('&')
        .find_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            (name == "after_seq").then(|| value.parse().ok()).flatten()
        })
        .unwrap_or(0)
}

/// Ask the upstream server to close after the response so `read_to_end` knows
/// where the response ends. Any existing `Connection` header is replaced.
fn with_connection_close(request: &[u8]) -> Vec<u8> {
    let Some(end) = find(request, b"\r\n\r\n") else {
        return request.to_vec();
    };
    let header_end = end + 4;
    let head = String::from_utf8_lossy(&request[..header_end]);
    let mut forwarded = String::new();
    for line in head.split("\r\n") {
        if line.is_empty() {
            continue;
        }
        if line
            .split_once(':')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case("connection"))
        {
            continue;
        }
        forwarded.push_str(line);
        forwarded.push_str("\r\n");
    }
    forwarded.push_str("Connection: close\r\n\r\n");
    let mut bytes = forwarded.into_bytes();
    bytes.extend_from_slice(&request[header_end..]);
    bytes
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
