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
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;
use std::time::Duration;

const IO_TIMEOUT: Duration = Duration::from_secs(30);

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Drop {
    None = 0,
    Response = 1,
    Request = 2,
}

/// A loopback proxy in front of a real server.
pub struct DroppingProxy {
    address: SocketAddr,
    mode: Arc<AtomicU8>,
}

impl DroppingProxy {
    /// Bind `port` on loopback and forward to `upstream`. The listener thread
    /// serves one connection per thread for the life of the process.
    pub fn start(upstream: SocketAddr, port: u16) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind the proxy listener");
        let address = listener.local_addr().expect("proxy address");
        let mode = Arc::new(AtomicU8::new(Drop::None as u8));
        let state = Arc::clone(&mode);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut client) = stream else {
                    continue;
                };
                let state = Arc::clone(&state);
                thread::spawn(move || {
                    let _ = relay(&mut client, upstream, &state);
                });
            }
        });
        Self { address, mode }
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Forward the next message POST and drop its response after the server
    /// has processed it.
    pub fn drop_next_response(&self) {
        self.mode.store(Drop::Response as u8, Ordering::SeqCst);
    }

    /// Drop the next message POST without forwarding it.
    pub fn drop_next_request(&self) {
        self.mode.store(Drop::Request as u8, Ordering::SeqCst);
    }
}

fn relay(client: &mut TcpStream, upstream: SocketAddr, mode: &AtomicU8) -> std::io::Result<()> {
    client.set_read_timeout(Some(IO_TIMEOUT))?;
    client.set_write_timeout(Some(IO_TIMEOUT))?;
    let request = read_request(client)?;
    if request.is_empty() {
        return Ok(());
    }
    let is_publish = is_message_publish(&request);
    let drop = mode.load(Ordering::SeqCst);
    if is_publish && drop == Drop::Request as u8 {
        mode.store(Drop::None as u8, Ordering::SeqCst);
        let _ = client.shutdown(Shutdown::Both);
        return Ok(());
    }

    let mut server = TcpStream::connect(upstream)?;
    server.set_read_timeout(Some(IO_TIMEOUT))?;
    server.set_write_timeout(Some(IO_TIMEOUT))?;
    server.write_all(&with_connection_close(&request))?;
    server.flush()?;
    let response = read_to_end(&mut server);

    if is_publish && drop == Drop::Response as u8 {
        mode.store(Drop::None as u8, Ordering::SeqCst);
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

fn is_message_publish(request: &[u8]) -> bool {
    let Some(end) = find(request, b"\r\n") else {
        return false;
    };
    let line = String::from_utf8_lossy(&request[..end]);
    let mut parts = line.split_whitespace();
    let Some(method) = parts.next() else {
        return false;
    };
    let Some(target) = parts.next() else {
        return false;
    };
    method == "POST" && target.starts_with("/v1/channels/") && target.ends_with("/messages")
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
