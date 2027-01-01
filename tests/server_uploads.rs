//! F-029 resumable attachment transport integration tests.
//!
//! Real `postquay serve` binary, synthetic accounts and one-use
//! invites only. The 150 MiB acceptance stream is generated deterministically at
//! test time and never committed as a fixture. No paid host or live channel is
//! contacted.

mod support;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::time::Duration;
use support::proxy::DroppingProxy;
use support::server::{
    OrganisationSeed, TestServer, config_text, delete, get, invite, post, private_tempdir,
    wait_until_ready,
};

const ORG: &str = "55555555-5555-4555-8555-555555555555";
const OTHER_ORG: &str = "66666666-6666-4666-8666-666666666666";
const CHUNK: usize = 1024 * 1024;
const MIB: u64 = 1024 * 1024;

fn start() -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [
        OrganisationSeed {
            id: ORG,
            name: "Synthetic",
            admin: "subject-a",
        },
        OrganisationSeed {
            id: OTHER_ORG,
            name: "Other",
            admin: "subject-o",
        },
    ];
    std::fs::write(
        &config,
        config_text(directory.path(), "127.0.0.1:0", &seeds),
    )
    .expect("write config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn exchange(server: &TestServer, subject: &str, hostname: &str) -> Value {
    let body = json!({
        "invite": invite(server.address, subject, ORG),"device": {"hostname_label": hostname, "platform": "linux"},
    });
    let (status, value) = post(server.address, "/v1/auth/exchange", &body, None);
    assert_eq!(status, 200, "exchange failed: {value}");
    value
}

fn access(value: &Value) -> String {
    value["access_token"]
        .as_str()
        .expect("access token")
        .to_owned()
}

fn device_id(value: &Value) -> String {
    value["device"]["device_id"]
        .as_str()
        .expect("device id")
        .to_owned()
}

fn add_member(server: &TestServer, admin_token: &str, subject: &str) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({"role": "member", "kind": "human", "name": subject}),
        Some(admin_token),
    );
    assert_eq!(status, 201, "add member failed: {body}");
    body
}

fn create_channel(server: &TestServer, token: &str) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/channels",
        &json!({"name": "pilot", "agent": "infra"}),
        Some(token),
    );
    assert_eq!(status, 201, "channel creation failed: {body}");
    body
}

fn create_session(server: &TestServer, token: &str, channel_id: &str, agent_id: &str) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/sessions",
        &json!({"channel_id": channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
        Some(token),
    );
    assert_eq!(status, 201, "session creation failed: {body}");
    body
}

fn reserve(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/uploads"),
        body,
        Some(token),
    )
}

fn reservation_body(
    operation_id: &str,
    message_id: &str,
    session_id: &str,
    index: i64,
    name: &str,
    size: u64,
    sha: &str,
) -> Value {
    json!({
        "operation_id": operation_id,
        "message_id": message_id,
        "generation": 1,
        "session_id": session_id,
        "manifest_index": index,
        "name": name,
        "size_bytes": size,
        "sha256": sha,
    })
}

/// One chunked PATCH. Returns the parsed JSON or the transport error.
#[allow(clippy::result_large_err)]
fn patch_chunk(
    address: std::net::SocketAddr,
    token: &str,
    upload_id: &str,
    offset: u64,
    bytes: &[u8],
) -> Result<(u16, Value), ureq::Error> {
    let url = format!("http://{address}/v1/uploads/{upload_id}?offset={offset}");
    let response = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build()
        .patch(&url)
        .set("authorization", &format!("Bearer {token}"))
        .set("content-type", "application/octet-stream")
        .send_bytes(bytes);
    match response {
        Ok(response) => Ok((response.status(), support::server::read_json(response))),
        Err(ureq::Error::Status(status, response)) => {
            Ok((status, support::server::read_json(response)))
        }
        Err(error) => Err(error),
    }
}

fn publish(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        body,
        Some(token),
    )
}

/// Deterministic synthetic bytes at an absolute stream offset.
fn chunk_bytes(offset: u64, length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| {
            let position = offset + index as u64;
            (position.wrapping_mul(31) ^ (position >> 11)) as u8
        })
        .collect()
}

fn stream_digest(size: u64) -> String {
    let mut hasher = Sha256::new();
    let mut offset = 0u64;
    while offset < size {
        let length = ((size - offset) as usize).min(CHUNK);
        hasher.update(chunk_bytes(offset, length));
        offset += length as u64;
    }
    format!("{:x}", hasher.finalize())
}

fn download(
    address: std::net::SocketAddr,
    token: &str,
    channel_id: &str,
    message_id: &str,
    index: i64,
) -> (u16, Vec<u8>) {
    let url = format!(
        "http://{address}/v1/channels/{channel_id}/messages/{message_id}/attachments/{index}"
    );
    match ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build()
        .get(&url)
        .set("authorization", &format!("Bearer {token}"))
        .call()
    {
        Ok(response) => {
            // A browser must save the file, never show or run it.
            let header = |name| response.header(name).unwrap_or_default();
            assert!(header("content-disposition").starts_with("attachment; filename="));
            assert_eq!(header("x-content-type-options"), "nosniff");
            let status = response.status();
            let mut bytes = Vec::new();
            response
                .into_reader()
                .read_to_end(&mut bytes)
                .expect("read the blob");
            (status, bytes)
        }
        Err(ureq::Error::Status(status, response)) => {
            let mut bytes = Vec::new();
            let _ = response.into_reader().read_to_end(&mut bytes);
            (status, bytes)
        }
        Err(error) => panic!("download failed: {error}"),
    }
}

fn download_range(
    address: std::net::SocketAddr,
    token: &str,
    channel_id: &str,
    message_id: &str,
    index: i64,
    range: &str,
) -> (u16, Vec<u8>) {
    let url = format!(
        "http://{address}/v1/channels/{channel_id}/messages/{message_id}/attachments/{index}"
    );
    match ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build()
        .get(&url)
        .set("authorization", &format!("Bearer {token}"))
        .set("range", range)
        .call()
    {
        Ok(response) => {
            let status = response.status();
            let mut bytes = Vec::new();
            response
                .into_reader()
                .read_to_end(&mut bytes)
                .expect("read the range");
            (status, bytes)
        }
        Err(ureq::Error::Status(status, response)) => {
            let mut bytes = Vec::new();
            let _ = response.into_reader().read_to_end(&mut bytes);
            (status, bytes)
        }
        Err(error) => panic!("range download failed: {error}"),
    }
}

/// Add a member to the channel by invitation and return its agent ID.
fn invite_and_redeem(
    server: &TestServer,
    admin_token: &str,
    member_token: &str,
    member_account: &str,
    channel_id: &str,
    agent_name: &str,
) -> String {
    let (status, invitation) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/invitations"),
        &json!({"intended_account_id": member_account, "agent_name": agent_name}),
        Some(admin_token),
    );
    assert_eq!(status, 201, "{invitation}");
    let invite = invitation["invite"].as_str().expect("invite");
    let rest = invite.strip_prefix("postquay://").expect("invite scheme");
    let (_origin, rest) = rest.split_once("/join/").expect("join path");
    let (invite_id, secret) = rest.split_once('#').expect("invite id and secret");
    let (status, redeemed) = post(
        server.address,
        "/v1/invitations/redeem",
        &json!({"invite_id": invite_id, "secret": secret}),
        Some(member_token),
    );
    assert_eq!(status, 200, "{redeemed}");
    redeemed["agent_id"].as_str().expect("agent id").to_owned()
}

/// Upload one synthetic file and return its upload ID and digest.
#[allow(clippy::too_many_arguments)] // The route parameters are explicit in tests.
fn upload_file(
    server: &TestServer,
    token: &str,
    channel_id: &str,
    session_id: &str,
    message_id: &str,
    operation_id: &str,
    name: &str,
    bytes: &[u8],
) -> (String, String) {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let sha = format!("{:x}", hasher.finalize());
    let body = reservation_body(
        operation_id,
        message_id,
        session_id,
        1,
        name,
        bytes.len() as u64,
        &sha,
    );
    let (status, reserved) = reserve(server, token, channel_id, &body);
    assert_eq!(status, 201, "{reserved}");
    let upload_id = reserved["upload_id"].as_str().expect("upload").to_owned();
    if !bytes.is_empty() {
        let (status, body) = patch_chunk(server.address, token, &upload_id, 0, bytes)
            .unwrap_or_else(|error| panic!("chunk failed: {error}"));
        assert_eq!(status, 200, "{body}");
    }
    let (status, completed) = post(
        server.address,
        &format!("/v1/uploads/{upload_id}/complete"),
        &json!({}),
        Some(token),
    );
    assert_eq!(status, 200, "{completed}");
    (upload_id, sha)
}

fn upload_bytes(
    address: std::net::SocketAddr,
    token: &str,
    upload_id: &str,
    from: u64,
    size: u64,
) -> u64 {
    let mut offset = from;
    while offset < size {
        let length = ((size - offset) as usize).min(CHUNK);
        let bytes = chunk_bytes(offset, length);
        let (status, body) = patch_chunk(address, token, upload_id, offset, &bytes)
            .unwrap_or_else(|error| panic!("chunk at {offset} failed: {error}"));
        assert_eq!(status, 200, "chunk at {offset} refused: {body}");
        offset = body["offset"].as_u64().expect("offset");
    }
    offset
}

fn server_row(server: &TestServer, sql: &str, upload_id: &str) -> Option<(String, i64)> {
    let connection = rusqlite::Connection::open(server.database()).expect("open database");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    connection
        .query_row(sql, [upload_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .ok()
}

fn attachment_count(server: &TestServer, channel_id: &str, message_id: &str) -> i64 {
    let connection = support::server::open_db(server.database());
    connection
        .query_row(
            "SELECT count(*) FROM message_attachments WHERE channel_id = ?1 AND message_id = ?2",
            rusqlite::params![channel_id, message_id],
            |row| row.get(0),
        )
        .expect("attachment count")
}

/// Neither the file of a message nor an upload that is under way.
#[test]
fn another_organisation_reaches_no_file() {
    let server = start();
    let token = access(&exchange(&server, "subject-a", "host-a"));
    let login = json!({
        "invite": invite(server.address, "subject-o", OTHER_ORG),
        "device": {"hostname_label": "host-o", "platform": "linux"},
    });
    let (status, login) = post(server.address, "/v1/auth/exchange", &login, None);
    assert_eq!(status, 200, "{login}");
    let other = access(&login);

    let channel = create_channel(&server, &token);
    let channel_id = channel["channel_id"].as_str().expect("channel");
    let agent_id = channel["agent_id"].as_str().expect("agent");
    let session = create_session(&server, &token, channel_id, agent_id);
    let session_id = session["session_id"].as_str().expect("session");
    let id = || uuid::Uuid::new_v4().to_string();
    let (message_id, operation_id, bytes) = (id(), id(), b"synthetic evidence");
    let (upload_id, sha) = upload_file(
        &server,
        &token,
        channel_id,
        session_id,
        &message_id,
        &operation_id,
        "evidence.txt",
        bytes,
    );
    let (status, published) = publish(
        &server,
        &token,
        channel_id,
        &json!({
            "message_id": message_id,
            "operation_id": operation_id,
            "generation": 1,
            "session_id": session_id,
            "kind": "status",
            "subject": "Evidence",
            "body": "See the file.",
            "attachments": [{
                "manifest_index": 1,
                "upload_id": upload_id,
                "name": "evidence.txt",
                "size_bytes": bytes.len(),
                "sha256": sha,
            }],
        }),
    );
    assert_eq!(status, 201, "{published}");
    let (status, read) = download(server.address, &token, channel_id, &message_id, 1);
    assert_eq!((status, &read[..]), (200, &bytes[..]));
    let (status, read) = download(server.address, &other, channel_id, &message_id, 1);
    assert_eq!(status, 404);
    let refusal: Value = serde_json::from_slice(&read).expect("an error");
    assert_eq!(refusal["error"]["code"].as_str(), Some("not_found"));

    let size = bytes.len() as u64;
    let open = reservation_body(&id(), &id(), session_id, 1, "open.txt", size, &sha);
    let (status, reserved) = reserve(&server, &token, channel_id, &open);
    assert_eq!(status, 201, "{reserved}");
    let upload = reserved["upload_id"].as_str().expect("upload");
    let path = format!("/v1/uploads/{upload}");
    let complete = format!("{path}/complete");
    let answers = [
        reserve(&server, &other, channel_id, &open),
        patch_chunk(server.address, &other, upload, 0, bytes).expect("an answer"),
        get(server.address, &path, Some(&other)),
        post(server.address, &complete, &json!({}), Some(&other)),
        delete(server.address, &path, Some(&other)),
    ];
    for (number, (status, body)) in answers.iter().enumerate() {
        assert_eq!(*status, 404, "{number}: {body}");
        assert_eq!(
            body["error"]["code"].as_str(),
            Some("not_found"),
            "{number}"
        );
    }
    let (status, kept) = get(server.address, &path, Some(&token));
    assert_eq!(status, 200, "{kept}");
    assert_eq!(kept["offset"].as_u64(), Some(0));
}

#[test]
fn offset_checked_upload_publish_and_download() {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a");
    let admin_token = access(&admin);
    let member = add_member(&server, &admin_token, "subject-b");
    assert_eq!(member["role"].as_str(), Some("member"));
    let member_login = exchange(&server, "subject-b", "host-b");
    let member_token = access(&member_login);

    let channel = create_channel(&server, &admin_token);
    let channel_id = channel["channel_id"].as_str().expect("channel").to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &admin_token, &channel_id, &agent_id);
    let session_id = session["session_id"].as_str().expect("session").to_owned();

    let size = (2 * MIB) + (MIB / 2);
    let sha = stream_digest(size);
    let operation_id = uuid::Uuid::new_v4().to_string();
    let message_id = uuid::Uuid::new_v4().to_string();
    let body = reservation_body(
        &operation_id,
        &message_id,
        &session_id,
        1,
        "evidence.bin",
        size,
        &sha,
    );
    let (status, reserved) = reserve(&server, &admin_token, &channel_id, &body);
    assert_eq!(status, 201, "{reserved}");
    let upload_id = reserved["upload_id"].as_str().expect("upload").to_owned();
    assert_eq!(reserved["offset"].as_u64(), Some(0));
    assert_eq!(reserved["state"].as_str(), Some("reserved"));

    // The same reservation is idempotent.
    let (status, repeat) = reserve(&server, &admin_token, &channel_id, &body);
    assert_eq!(status, 201);
    assert_eq!(repeat["upload_id"].as_str(), Some(upload_id.as_str()));

    // A changed manifest is a conflict.
    let mut changed = body.clone();
    changed["sha256"] = json!("b".repeat(64));
    let (status, conflict) = reserve(&server, &admin_token, &channel_id, &changed);
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(
        conflict["error"]["code"].as_str(),
        Some("operation_conflict")
    );

    // A foreign sender gets the uniform 404 for status and cancel.
    let (status, _) = get(
        server.address,
        &format!("/v1/uploads/{upload_id}"),
        Some(&member_token),
    );
    assert_eq!(status, 404);
    let (status, _) = delete(
        server.address,
        &format!("/v1/uploads/{upload_id}"),
        Some(&member_token),
    );
    assert_eq!(status, 404);

    // A stale generation is refused at reservation time.
    let mut stale = reservation_body(
        &uuid::Uuid::new_v4().to_string(),
        &uuid::Uuid::new_v4().to_string(),
        &session_id,
        1,
        "stale.bin",
        1,
        &"a".repeat(64),
    );
    stale["generation"] = json!(9);
    let (status, stale_body) = reserve(&server, &admin_token, &channel_id, &stale);
    assert_eq!(status, 409, "{stale_body}");
    assert_eq!(
        stale_body["error"]["code"].as_str(),
        Some("stale_generation")
    );

    // One accepted 1 MiB chunk.
    let first = chunk_bytes(0, CHUNK);
    let (status, body) =
        patch_chunk(server.address, &admin_token, &upload_id, 0, &first).expect("first chunk");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["offset"].as_u64(), Some(MIB));

    // A chunk over 1 MiB is 413 and grows nothing.
    let oversized = chunk_bytes(MIB, CHUNK + 1);
    let (status, body) = patch_chunk(server.address, &admin_token, &upload_id, MIB, &oversized)
        .expect("oversized chunk");
    assert_eq!(status, 413, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("request_too_large"));
    assert_eq!(
        server_row(
            &server,
            "SELECT state, durable_offset FROM uploads WHERE upload_id = ?1",
            &upload_id
        )
        .map(|(_, offset)| offset),
        Some(MIB as i64),
        "a refused chunk never grows the stage"
    );

    // An offset mismatch reports the current offset and never appends.
    let (status, mismatch) =
        patch_chunk(server.address, &admin_token, &upload_id, 0, &first).expect("mismatch");
    assert_eq!(status, 409, "{mismatch}");
    assert_eq!(
        mismatch["error"]["code"].as_str(),
        Some("upload_offset_mismatch")
    );
    assert_eq!(mismatch["offset"].as_u64(), Some(MIB));

    // Repair a lost response with GET.
    let (status, current) = get(
        server.address,
        &format!("/v1/uploads/{upload_id}"),
        Some(&admin_token),
    );
    assert_eq!(status, 200);
    assert_eq!(current["offset"].as_u64(), Some(MIB));

    // Finish with a smaller final chunk.
    let end = upload_bytes(server.address, &admin_token, &upload_id, MIB, size);
    assert_eq!(end, size);

    let (status, completed) = post(
        server.address,
        &format!("/v1/uploads/{upload_id}/complete"),
        &json!({}),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{completed}");
    let blob_id = completed["blob_id"].as_str().expect("blob").to_owned();
    assert_eq!(completed["size_bytes"].as_u64(), Some(size));
    assert_eq!(completed["sha256"].as_str(), Some(sha.as_str()));

    // A complete upload cannot be cancelled.
    let (status, not_cancellable) = delete(
        server.address,
        &format!("/v1/uploads/{upload_id}"),
        Some(&admin_token),
    );
    assert_eq!(status, 409, "{not_cancellable}");
    assert_eq!(
        not_cancellable["error"]["code"].as_str(),
        Some("upload_not_cancellable")
    );

    // Publish with the committed reference.
    let publish_body = json!({
        "message_id": message_id,
        "operation_id": operation_id,
        "generation": 1,
        "session_id": session_id,
        "kind": "status",
        "subject": "",
        "body": "attachment evidence",
        "attachments": [{
            "upload_id": upload_id,
            "manifest_index": 1,
            "name": "evidence.bin",
            "size_bytes": size,
            "sha256": sha,
        }],
    });
    let (status, published) = publish(&server, &admin_token, &channel_id, &publish_body);
    assert_eq!(status, 201, "{published}");
    assert_eq!(published["message_id"].as_str(), Some(message_id.as_str()));
    assert_eq!(attachment_count(&server, &channel_id, &message_id), 1);

    // The events page carries the committed manifest.
    let (status, page) = get(
        server.address,
        &format!("/v1/channels/{channel_id}/events?after_seq=0"),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{page}");
    let message = page["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter_map(|event| event.get("message"))
        .find(|message| message["message_id"].as_str() == Some(message_id.as_str()))
        .expect("published message in the page");
    let attachments = message["attachments"].as_array().expect("attachments");
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0]["file_id"].as_i64(), Some(1));
    assert_eq!(attachments[0]["name"].as_str(), Some("evidence.bin"));
    assert_eq!(attachments[0]["size_bytes"].as_u64(), Some(size));
    assert_eq!(attachments[0]["sha256"].as_str(), Some(sha.as_str()));
    assert_eq!(attachments[0]["verified"].as_bool(), Some(true));

    // The whole blob downloads byte for byte.
    let (status, bytes) = download(server.address, &admin_token, &channel_id, &message_id, 1);
    assert_eq!(status, 200);
    assert_eq!(bytes.len() as u64, size);
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    assert_eq!(format!("{:x}", hasher.finalize()), sha);

    // A single Range returns 206 with exactly the requested bytes.
    let (status, ranged) = download_range(
        server.address,
        &admin_token,
        &channel_id,
        &message_id,
        1,
        "bytes=1024-2047",
    );
    assert_eq!(status, 206);
    assert_eq!(ranged.len(), 1024);
    assert_eq!(ranged, bytes[1024..2048].to_vec());

    // An invalid or multi-range is 416.
    let (status, _) = download_range(
        server.address,
        &admin_token,
        &channel_id,
        &message_id,
        1,
        "bytes=0-1,3-4",
    );
    assert_eq!(status, 416);
    let (status, _) = download_range(
        server.address,
        &admin_token,
        &channel_id,
        &message_id,
        1,
        &format!("bytes={size}-"),
    );
    assert_eq!(status, 416);

    // Another account cannot download the committed blob.
    let (status, _) = download(server.address, &member_token, &channel_id, &message_id, 1);
    assert_eq!(status, 404);

    // A missing manifest index is a uniform 404.
    let (status, _) = download(server.address, &admin_token, &channel_id, &message_id, 2);
    assert_eq!(status, 404);

    // A second reservation can be cancelled and the stage is gone.
    let cancel_message = uuid::Uuid::new_v4().to_string();
    let cancel_body = reservation_body(
        &uuid::Uuid::new_v4().to_string(),
        &cancel_message,
        &session_id,
        1,
        "draft.bin",
        4,
        &"c".repeat(64),
    );
    let (status, cancel_reserved) = reserve(&server, &admin_token, &channel_id, &cancel_body);
    assert_eq!(status, 201, "{cancel_reserved}");
    let cancel_id = cancel_reserved["upload_id"]
        .as_str()
        .expect("cancel upload")
        .to_owned();
    let (status, _) =
        patch_chunk(server.address, &admin_token, &cancel_id, 0, b"abcd").expect("cancel chunk");
    assert_eq!(status, 200);
    let (status, body) = delete(
        server.address,
        &format!("/v1/uploads/{cancel_id}"),
        Some(&admin_token),
    );
    assert_eq!(status, 204, "{body}");
    assert_eq!(
        server_row(
            &server,
            "SELECT state, durable_offset FROM uploads WHERE upload_id = ?1",
            &cancel_id
        )
        .map(|(state, _)| state),
        Some("cancelled".to_owned())
    );
    let stage = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .join("stage")
        .join(&channel_id)
        .join(&cancel_id);
    assert!(!stage.exists(), "a cancelled upload loses its stage file");
    // Idempotent cancel.
    let (status, _) = delete(
        server.address,
        &format!("/v1/uploads/{cancel_id}"),
        Some(&admin_token),
    );
    assert_eq!(status, 204);

    // An expired reservation is 410 for a chunk and for completion.
    let expired_message = uuid::Uuid::new_v4().to_string();
    let expired_body = reservation_body(
        &uuid::Uuid::new_v4().to_string(),
        &expired_message,
        &session_id,
        1,
        "expired.bin",
        4,
        &"d".repeat(64),
    );
    let (status, expired) = reserve(&server, &admin_token, &channel_id, &expired_body);
    assert_eq!(status, 201, "{expired}");
    let expired_id = expired["upload_id"]
        .as_str()
        .expect("expired upload")
        .to_owned();
    {
        let connection = rusqlite::Connection::open(server.database()).expect("database");
        connection
            .busy_timeout(Duration::from_secs(5))
            .expect("busy timeout");
        connection
            .execute(
                "UPDATE uploads SET state = 'expired' WHERE upload_id = ?1",
                [&expired_id],
            )
            .expect("expire");
    }
    let (status, expired_chunk) =
        patch_chunk(server.address, &admin_token, &expired_id, 0, b"abcd").expect("expired chunk");
    assert_eq!(status, 410, "{expired_chunk}");
    assert_eq!(
        expired_chunk["error"]["code"].as_str(),
        Some("upload_expired")
    );
    let (status, _) = post(
        server.address,
        &format!("/v1/uploads/{expired_id}/complete"),
        &json!({}),
        Some(&admin_token),
    );
    assert_eq!(status, 410);

    // A reservation whose sliding expiry elapsed but whose state was never
    // swept is reset when replayed: offset 0, the stale stage is discarded and
    // the next chunk starts over. Without this the send could never resume.
    let elapsed_message = uuid::Uuid::new_v4().to_string();
    let elapsed_body = reservation_body(
        &uuid::Uuid::new_v4().to_string(),
        &elapsed_message,
        &session_id,
        1,
        "elapsed.bin",
        4,
        &"e".repeat(64),
    );
    let (status, elapsed) = reserve(&server, &admin_token, &channel_id, &elapsed_body);
    assert_eq!(status, 201, "{elapsed}");
    let elapsed_id = elapsed["upload_id"]
        .as_str()
        .expect("elapsed upload")
        .to_owned();
    let (status, _) =
        patch_chunk(server.address, &admin_token, &elapsed_id, 0, b"\0a").expect("elapsed chunk");
    assert_eq!(status, 200);
    {
        let connection = rusqlite::Connection::open(server.database()).expect("database");
        connection
            .busy_timeout(Duration::from_secs(5))
            .expect("busy timeout");
        connection
            .execute(
                "UPDATE uploads SET expires_at = '2000-01-01T00:00:00Z'
                 WHERE upload_id = ?1",
                [&elapsed_id],
            )
            .expect("elapse the expiry");
    }
    let (status, replay) = reserve(&server, &admin_token, &channel_id, &elapsed_body);
    assert_eq!(status, 201, "{replay}");
    assert_eq!(replay["upload_id"].as_str(), Some(elapsed_id.as_str()));
    assert_eq!(replay["offset"].as_u64(), Some(0), "{replay}");
    assert_eq!(replay["state"].as_str(), Some("reserved"));
    let elapsed_stage = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .join("stage")
        .join(&channel_id)
        .join(&elapsed_id);
    assert!(
        !elapsed_stage.exists(),
        "an elapsed reservation discards its stage on replay"
    );
    let (status, _) =
        patch_chunk(server.address, &admin_token, &elapsed_id, 0, b"abcd").expect("reset chunk");
    assert_eq!(status, 200, "the reset reservation accepts a chunk at zero");

    // A zero-byte attachment completes without any chunk on a fresh channel:
    // its stage and files directories do not exist yet, so completion must
    // create them and commit an empty blob.
    let (status, empty_channel) = post(
        server.address,
        "/v1/channels",
        &json!({"name": "empty-pilot", "agent": "empty-infra"}),
        Some(&admin_token),
    );
    assert_eq!(status, 201, "{empty_channel}");
    let empty_channel_id = empty_channel["channel_id"]
        .as_str()
        .expect("empty channel")
        .to_owned();
    let empty_agent_id = empty_channel["agent_id"]
        .as_str()
        .expect("empty agent")
        .to_owned();
    let empty_session = create_session(&server, &admin_token, &empty_channel_id, &empty_agent_id);
    let empty_session_id = empty_session["session_id"]
        .as_str()
        .expect("empty session")
        .to_owned();
    let empty_message = uuid::Uuid::new_v4().to_string();
    let empty_body = reservation_body(
        &uuid::Uuid::new_v4().to_string(),
        &empty_message,
        &empty_session_id,
        1,
        "empty.txt",
        0,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    );
    let (status, empty) = reserve(&server, &admin_token, &empty_channel_id, &empty_body);
    assert_eq!(status, 201, "{empty}");
    let empty_id = empty["upload_id"]
        .as_str()
        .expect("empty upload")
        .to_owned();
    let (status, empty_completed) = post(
        server.address,
        &format!("/v1/uploads/{empty_id}/complete"),
        &json!({}),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{empty_completed}");
    assert_eq!(empty_completed["size_bytes"].as_u64(), Some(0));
    let empty_blob = empty_completed["blob_id"]
        .as_str()
        .expect("empty blob")
        .to_owned();
    let empty_file = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .join("files")
        .join(&empty_channel_id)
        .join(&empty_blob);
    assert_eq!(
        std::fs::metadata(&empty_file).expect("empty blob").len(),
        0,
        "a zero-byte blob is committed as an empty file"
    );

    // The JSON request cap is unchanged for every JSON route.
    let mut huge = body.clone();
    huge["name"] = json!("x".repeat(140 * 1024));
    let url = format!("http://{}/v1/channels/{channel_id}/uploads", server.address);
    let huge_status = match ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build()
        .post(&url)
        .set("authorization", &format!("Bearer {admin_token}"))
        .send_json(huge)
    {
        Ok(response) => response.status(),
        Err(ureq::Error::Status(status, _)) => status,
        // The server may answer 413 and close before the client finishes
        // writing the oversized body; the client then sees the closed socket
        // instead of the status. Either way the body was refused unread.
        Err(ureq::Error::Transport(transport))
            if transport.kind() == ureq::ErrorKind::Io
                && (transport.to_string().contains("Broken pipe")
                    || transport.to_string().contains("Connection reset")) =>
        {
            413
        }
        Err(error) => panic!("huge JSON request failed: {error}"),
    };
    assert_eq!(huge_status, 413, "a JSON body over 128 KiB stays refused");

    // The blob row is immutable and the size/digest are recorded.
    let connection = support::server::open_db(server.database());
    let (stored_size, stored_sha): (i64, String) = connection
        .query_row(
            "SELECT size_bytes, sha256 FROM blobs WHERE blob_id = ?1",
            [&blob_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("blob row");
    assert_eq!(stored_size as u64, size);
    assert_eq!(stored_sha, sha);
}

#[test]
fn a_digest_mismatch_discards_the_stage_and_commits_no_blob() {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a");
    let admin_token = access(&admin);

    let channel = create_channel(&server, &admin_token);
    let channel_id = channel["channel_id"].as_str().expect("channel").to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &admin_token, &channel_id, &agent_id);
    let session_id = session["session_id"].as_str().expect("session").to_owned();

    let size = 4096u64;
    let sha = stream_digest(size);
    let operation_id = uuid::Uuid::new_v4().to_string();
    let message_id = uuid::Uuid::new_v4().to_string();
    let body = reservation_body(
        &operation_id,
        &message_id,
        &session_id,
        1,
        "changed.bin",
        size,
        &sha,
    );
    let (status, reserved) = reserve(&server, &admin_token, &channel_id, &body);
    assert_eq!(status, 201, "{reserved}");
    let upload_id = reserved["upload_id"].as_str().expect("upload").to_owned();

    // The bytes differ from the reserved digest.
    let mut wrong = chunk_bytes(0, size as usize);
    wrong[0] ^= 0xff;
    let (status, chunk) =
        patch_chunk(server.address, &admin_token, &upload_id, 0, &wrong).expect("wrong chunk");
    assert_eq!(status, 200, "{chunk}");
    let (status, failed) = post(
        server.address,
        &format!("/v1/uploads/{upload_id}/complete"),
        &json!({}),
        Some(&admin_token),
    );
    assert_eq!(status, 400, "{failed}");
    assert_eq!(
        failed["error"]["code"].as_str(),
        Some("upload_digest_mismatch")
    );
    assert_eq!(
        server_row(
            &server,
            "SELECT state, durable_offset FROM uploads WHERE upload_id = ?1",
            &upload_id
        )
        .map(|(state, _)| state),
        Some("failed".to_owned())
    );
    let stage = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .join("stage")
        .join(&channel_id)
        .join(&upload_id);
    assert!(!stage.exists(), "a digest mismatch discards the stage");
    let connection = support::server::open_db(server.database());
    let blobs: i64 = connection
        .query_row("SELECT count(*) FROM blobs", [], |row| row.get(0))
        .expect("blob count");
    assert_eq!(blobs, 0, "no blob commits after a digest mismatch");
    let attachments: i64 = connection
        .query_row("SELECT count(*) FROM message_attachments", [], |row| {
            row.get(0)
        })
        .expect("attachment count");
    assert_eq!(attachments, 0);
}

#[test]
fn a_150_mib_upload_resumes_over_a_broken_link_and_a_revoked_download_stops() {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a");
    let admin_token = access(&admin);
    let device = device_id(&admin);

    let channel = create_channel(&server, &admin_token);
    let channel_id = channel["channel_id"].as_str().expect("channel").to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &admin_token, &channel_id, &agent_id);
    let session_id = session["session_id"].as_str().expect("session").to_owned();

    let size = 150 * MIB;
    let sha = stream_digest(size);
    let operation_id = uuid::Uuid::new_v4().to_string();
    let message_id = uuid::Uuid::new_v4().to_string();
    let body = reservation_body(
        &operation_id,
        &message_id,
        &session_id,
        1,
        "large.bin",
        size,
        &sha,
    );
    let (status, reserved) = reserve(&server, &admin_token, &channel_id, &body);
    assert_eq!(status, 201, "{reserved}");
    let upload_id = reserved["upload_id"].as_str().expect("upload").to_owned();

    // A byte-counting proxy cuts the link after 70 MiB.
    let proxy = DroppingProxy::start(server.address, 0);
    proxy.cut_upload_after(70 * MIB);
    let mut offset = 0u64;
    let mut broken = false;
    while offset < size {
        let length = ((size - offset) as usize).min(CHUNK);
        let bytes = chunk_bytes(offset, length);
        match patch_chunk(proxy.address(), &admin_token, &upload_id, offset, &bytes) {
            Ok((status, body)) => {
                assert_eq!(status, 200, "chunk at {offset}: {body}");
                offset = body["offset"].as_u64().expect("offset");
            }
            Err(_) => {
                broken = true;
                break;
            }
        }
    }
    assert!(broken, "the proxy must break the link mid-transfer");
    assert_eq!(proxy.upload_bytes_forwarded(), 70 * MIB);

    // Resume from the durable offset reported by the server.
    let (status, current) = get(
        server.address,
        &format!("/v1/uploads/{upload_id}"),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{current}");
    let durable = current["offset"].as_u64().expect("offset");
    assert_eq!(durable, 70 * MIB, "only committed bytes survive the break");
    let end = upload_bytes(server.address, &admin_token, &upload_id, durable, size);
    assert_eq!(end, size);

    let (status, completed) = post(
        server.address,
        &format!("/v1/uploads/{upload_id}/complete"),
        &json!({}),
        Some(&admin_token),
    );
    assert_eq!(status, 200, "{completed}");
    assert_eq!(completed["size_bytes"].as_u64(), Some(size));
    assert_eq!(completed["sha256"].as_str(), Some(sha.as_str()));

    let publish_body = json!({
        "message_id": message_id,
        "operation_id": operation_id,
        "generation": 1,
        "session_id": session_id,
        "kind": "status",
        "subject": "",
        "body": "150 MiB evidence",
        "attachments": [{
            "upload_id": upload_id,
            "manifest_index": 1,
            "name": "large.bin",
            "size_bytes": size,
            "sha256": sha,
        }],
    });
    let (status, published) = publish(&server, &admin_token, &channel_id, &publish_body);
    assert_eq!(status, 201, "{published}");

    // The downloaded bytes equal the generated stream.
    let (status, bytes) = download(server.address, &admin_token, &channel_id, &message_id, 1);
    assert_eq!(status, 200);
    assert_eq!(bytes.len() as u64, size);
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    assert_eq!(format!("{:x}", hasher.finalize()), sha);
    drop(bytes);

    // Revoke the device during an open download. Stop reading for a moment so
    // the server cannot have passed the 16 MiB recheck before the revocation.
    let url = format!(
        "http://{}/v1/channels/{channel_id}/messages/{message_id}/attachments/1",
        server.address
    );
    let response = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .build()
        .get(&url)
        .set("authorization", &format!("Bearer {admin_token}"))
        .call()
        .expect("open the download");
    let mut reader = response.into_reader();
    let mut first = vec![0u8; MIB as usize];
    reader.read_exact(&mut first).expect("first MiB");
    let (status, _) = post(
        server.address,
        &format!("/v1/admin/devices/{device}/revoke"),
        &json!({}),
        Some(&admin_token),
    );
    assert_eq!(status, 204, "the device is revoked mid-download");
    let mut rest = Vec::new();
    let _ = reader.read_to_end(&mut rest);
    assert!(
        rest.len() as u64 <= 20 * MIB,
        "a revoked download stops at the next 16 MiB recheck, delivered {} bytes",
        rest.len() as u64 + MIB
    );

    // A fresh request after the revocation is refused.
    let (status, body) = download(server.address, &admin_token, &channel_id, &message_id, 1);
    assert_eq!(status, 401, "status {status}");
    let parsed: Value = serde_json::from_slice(&body).expect("JSON refusal body");
    assert_eq!(
        parsed["error"]["code"].as_str(),
        Some("device_revoked"),
        "{parsed}"
    );
}

#[test]
fn evidence_resolution_accepts_only_committed_same_thread_attachments() {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a");
    let admin_token = access(&admin);
    let member = add_member(&server, &admin_token, "subject-b");
    let member_account = member["account_id"]
        .as_str()
        .expect("member account")
        .to_owned();
    let member_login = exchange(&server, "subject-b", "host-b");
    let member_token = access(&member_login);

    let channel = create_channel(&server, &admin_token);
    let channel_id = channel["channel_id"].as_str().expect("channel").to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &admin_token, &channel_id, &agent_id);
    let session_id = session["session_id"].as_str().expect("session").to_owned();
    let member_agent = invite_and_redeem(
        &server,
        &admin_token,
        &member_token,
        &member_account,
        &channel_id,
        "builder",
    );
    let member_session = create_session(&server, &member_token, &channel_id, &member_agent);
    let member_session_id = member_session["session_id"]
        .as_str()
        .expect("member session")
        .to_owned();

    // A question with a committed attachment in its own thread.
    let question_id = uuid::Uuid::new_v4().to_string();
    let question_operation = uuid::Uuid::new_v4().to_string();
    let bytes = b"evidence";
    let (upload_id, sha) = upload_file(
        &server,
        &admin_token,
        &channel_id,
        &session_id,
        &question_id,
        &question_operation,
        "evidence.txt",
        bytes,
    );
    let question_body = json!({
        "message_id": question_id,
        "operation_id": question_operation,
        "generation": 1,
        "session_id": session_id,
        "kind": "question",
        "recipient": "builder",
        "subject": "deploy",
        "body": "Can you deploy?",
        "attachments": [{
            "upload_id": upload_id,
            "manifest_index": 1,
            "name": "evidence.txt",
            "size_bytes": bytes.len(),
            "sha256": sha,
        }],
    });
    let (status, published) = publish(&server, &admin_token, &channel_id, &question_body);
    assert_eq!(status, 201, "{published}");

    let answer = json!({
        "message_id": uuid::Uuid::new_v4().to_string(),
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "generation": 1,
        "session_id": member_session_id,
        "kind": "answer",
        "reply_to": question_id,
        "body": "Deployed.",
    });
    let (status, answered) = publish(&server, &member_token, &channel_id, &answer);
    assert_eq!(status, 201, "{answered}");

    let resolution = |evidence: Value| {
        json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session_id,
            "kind": "resolution",
            "reply_to": question_id,
            "body": "done",
            "evidence": evidence,
        })
    };

    // A committed same-thread reference passes.
    let (status, resolved) = publish(
        &server,
        &admin_token,
        &channel_id,
        &resolution(json!([{"message_id": question_id, "file_id": 1}])),
    );
    assert_eq!(status, 201, "{resolved}");

    // The same evidence on a fresh resolution operation replays the server
    // validation; the thread is resolved, so the reply rule refuses it first.
    let (status, again) = publish(
        &server,
        &admin_token,
        &channel_id,
        &resolution(json!([{"message_id": question_id, "file_id": 1}])),
    );
    assert_eq!(status, 409, "{again}");

    // A second thread with a committed attachment: referencing it from the
    // first thread is cross-thread and refused 400 invalid_evidence.
    let status_message = uuid::Uuid::new_v4().to_string();
    let status_operation = uuid::Uuid::new_v4().to_string();
    let (status_upload, status_sha) = upload_file(
        &server,
        &admin_token,
        &channel_id,
        &session_id,
        &status_message,
        &status_operation,
        "status.txt",
        b"status",
    );
    let (status, status_published) = publish(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "message_id": status_message,
            "operation_id": status_operation,
            "generation": 1,
            "session_id": session_id,
            "kind": "status",
            "subject": "",
            "body": "informational",
            "attachments": [{
                "upload_id": status_upload,
                "manifest_index": 1,
                "name": "status.txt",
                "size_bytes": 6,
                "sha256": status_sha,
            }],
        }),
    );
    assert_eq!(status, 201, "{status_published}");

    // Reopen a question thread in the same channel to test refusals against a
    // live thread (the first thread is resolved and would be refused earlier).
    let live_question = uuid::Uuid::new_v4().to_string();
    let live_operation = uuid::Uuid::new_v4().to_string();
    let (status, live) = publish(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "message_id": live_question,
            "operation_id": live_operation,
            "generation": 1,
            "session_id": session_id,
            "kind": "question",
            "recipient": "builder",
            "subject": "again",
            "body": "Another deploy?",
        }),
    );
    assert_eq!(status, 201, "{live}");
    let live_answer = json!({
        "message_id": uuid::Uuid::new_v4().to_string(),
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "generation": 1,
        "session_id": member_session_id,
        "kind": "answer",
        "reply_to": live_question,
        "body": "Deployed again.",
    });
    let (status, live_answered) = publish(&server, &member_token, &channel_id, &live_answer);
    assert_eq!(status, 201, "{live_answered}");

    let live_resolution = |evidence: Value| {
        json!({
            "message_id": uuid::Uuid::new_v4().to_string(),
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session_id,
            "kind": "resolution",
            "reply_to": live_question,
            "body": "done",
            "evidence": evidence,
        })
    };

    // A cross-thread reference is refused.
    let (status, cross_thread) = publish(
        &server,
        &admin_token,
        &channel_id,
        &live_resolution(json!([{"message_id": status_message, "file_id": 1}])),
    );
    assert_eq!(status, 400, "{cross_thread}");
    assert_eq!(
        cross_thread["error"]["code"].as_str(),
        Some("invalid_evidence")
    );

    // An unknown message or file ID is refused.
    let (status, unknown) = publish(
        &server,
        &admin_token,
        &channel_id,
        &live_resolution(json!([{
            "message_id": uuid::Uuid::new_v4().to_string(),
            "file_id": 1
        }])),
    );
    assert_eq!(status, 400, "{unknown}");
    assert_eq!(unknown["error"]["code"].as_str(), Some("invalid_evidence"));

    // A cross-channel reference is refused: a second channel's committed
    // attachment never validates against this channel.
    let (status, other_channel) = post(
        server.address,
        "/v1/channels",
        &json!({"name": "other", "agent": "infra"}),
        Some(&admin_token),
    );
    assert_eq!(status, 201, "{other_channel}");
    let other_channel_id = other_channel["channel_id"]
        .as_str()
        .expect("other channel")
        .to_owned();
    let other_agent = other_channel["agent_id"].as_str().expect("other agent");
    let other_session = create_session(&server, &admin_token, &other_channel_id, other_agent);
    let other_session_id = other_session["session_id"]
        .as_str()
        .expect("other session")
        .to_owned();
    let other_message = uuid::Uuid::new_v4().to_string();
    let other_operation = uuid::Uuid::new_v4().to_string();
    let (other_upload, other_sha) = upload_file(
        &server,
        &admin_token,
        &other_channel_id,
        &other_session_id,
        &other_message,
        &other_operation,
        "other.txt",
        b"other",
    );
    let (status, other_published) = publish(
        &server,
        &admin_token,
        &other_channel_id,
        &json!({
            "message_id": other_message,
            "operation_id": other_operation,
            "generation": 1,
            "session_id": other_session_id,
            "kind": "status",
            "subject": "",
            "body": "elsewhere",
            "attachments": [{
                "upload_id": other_upload,
                "manifest_index": 1,
                "name": "other.txt",
                "size_bytes": 5,
                "sha256": other_sha,
            }],
        }),
    );
    assert_eq!(status, 201, "{other_published}");
    let (status, cross_channel) = publish(
        &server,
        &admin_token,
        &channel_id,
        &live_resolution(json!([{"message_id": other_message, "file_id": 1}])),
    );
    assert_eq!(status, 400, "{cross_channel}");
    assert_eq!(
        cross_channel["error"]["code"].as_str(),
        Some("invalid_evidence")
    );

    // A refused resolution writes no resolution row.
    let connection = support::server::open_db(server.database());
    let resolutions: i64 = connection
        .query_row(
            "SELECT count(*) FROM messages WHERE channel_id = ?1 AND kind = 'resolution'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("resolution count");
    assert_eq!(resolutions, 1, "only the valid resolution committed");
}

/// An upload whose last step fails can still be finished: the bytes go back to
/// the stage, or the client is told to start the file again.
#[test]
fn an_upload_survives_a_failure_while_it_is_being_completed() {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a");
    let token = access(&admin);
    let channel = create_channel(&server, &token);
    let channel_id = channel["channel_id"].as_str().expect("channel").to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &token, &channel_id, &agent_id);
    let size = 4096u64;
    let body = reservation_body(
        &uuid::Uuid::new_v4().to_string(),
        &uuid::Uuid::new_v4().to_string(),
        session["session_id"].as_str().expect("session"),
        1,
        "notes.bin",
        size,
        &stream_digest(size),
    );
    let (status, reserved) = reserve(&server, &token, &channel_id, &body);
    assert_eq!(status, 201, "{reserved}");
    let upload_id = reserved["upload_id"].as_str().expect("upload").to_owned();
    let complete = || {
        post(
            server.address,
            &format!("/v1/uploads/{upload_id}/complete"),
            &json!({}),
            Some(&token),
        )
    };
    // Asking too early costs none of the bytes sent so far.
    for sent in [0, 1024] {
        upload_bytes(server.address, &token, &upload_id, 0, sent);
        let (status, early) = complete();
        assert_eq!(status, 400, "{early}");
        assert_eq!(
            early["error"]["code"].as_str(),
            Some("upload_size_mismatch")
        );
    }
    upload_bytes(server.address, &token, &upload_id, 1024, size);
    let stage = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .join("stage")
        .join(&channel_id)
        .join(&upload_id);

    // The database cannot record the finished upload.
    let blocker = support::server::open_db(server.database());
    blocker
        .execute_batch(
            "CREATE TRIGGER synthetic_failure BEFORE INSERT ON blobs
             BEGIN SELECT RAISE(ABORT, 'synthetic'); END",
        )
        .expect("fail the commit");
    let (status, refused) = complete();
    assert_eq!(status, 500, "{refused}");
    assert!(stage.exists(), "the bytes are kept for the retry");
    blocker
        .execute_batch("DROP TRIGGER synthetic_failure")
        .expect("repair");

    // A crash in the same place leaves a full row and no stage.
    let moved = stage.with_extension("moved");
    std::fs::rename(&stage, &moved).expect("lose the stage");
    let (status, refused) = complete();
    assert_eq!(status, 410, "{refused}");
    assert_eq!(refused["error"]["code"].as_str(), Some("upload_expired"));
    let (status, restarted) = reserve(&server, &token, &channel_id, &body);
    assert!(matches!(status, 200 | 201), "{restarted}");
    assert_eq!(restarted["offset"].as_u64(), Some(0));
    upload_bytes(server.address, &token, &upload_id, 0, size);
    let (status, completed) = complete();
    assert_eq!(status, 200, "{completed}");
}

#[test]
fn oversized_or_eof_chunk_does_not_corrupt_stage_before_complete() {
    let server = start();
    let admin = exchange(&server, "subject-a", "host-a");
    let token = access(&admin);
    let channel = create_channel(&server, &admin_token_of(&admin));
    let channel_id = channel["channel_id"].as_str().expect("channel").to_owned();
    let agent_id = channel["agent_id"].as_str().expect("agent").to_owned();
    let session = create_session(&server, &token, &channel_id, &agent_id);
    let session_id = session["session_id"].as_str().expect("session").to_owned();

    let payload = b"hello world!";
    let payload_sha = format!("{:x}", sha2::Sha256::digest(payload));
    let body = json!({
        "session_id": session_id,
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "message_id": uuid::Uuid::new_v4().to_string(),
        "generation": 1,
        "manifest_index": 1,
        "name": "exact.txt",
        "size_bytes": payload.len(),
        "sha256": payload_sha,
    });
    let (status, reserved) = reserve(&server, &token, &channel_id, &body);
    assert!(matches!(status, 200 | 201), "{reserved}");
    let upload_id = reserved["upload_id"].as_str().expect("upload").to_owned();

    // Oversized chunk at offset 0 (longer than size_bytes) must be rejected
    // with 400 upload_size_mismatch without writing past size_bytes (3SM38-02).
    let (status, err) =
        patch_chunk(server.address, &token, &upload_id, 0, &[b'x'; 32]).expect("patch");
    assert_eq!(status, 400, "{err}");
    assert_eq!(err["error"]["code"], "upload_size_mismatch");

    // Upload the exact bytes cleanly.
    let (status, ok) = patch_chunk(server.address, &token, &upload_id, 0, payload).expect("patch");
    assert_eq!(status, 200, "{ok}");

    // Stray chunk at offset == size_bytes must be rejected immediately without
    // growing the stage file (3SM38-02).
    let (status, err) = patch_chunk(
        server.address,
        &token,
        &upload_id,
        payload.len() as u64,
        b"extra",
    )
    .expect("patch");
    assert_eq!(status, 400, "{err}");
    assert_eq!(err["error"]["code"], "upload_size_mismatch");

    let stage = server
        .directory
        .as_ref()
        .expect("directory")
        .path()
        .join("stage")
        .join(&channel_id)
        .join(&upload_id);

    // Stray chunk at offset == size_bytes using an open chunked stream (no
    // terminating 0-length chunk yet) must NOT grow the stage file past
    // size_bytes even while the request body remains open (3SM38-02).
    {
        use std::io::Write;
        let mut stream = std::net::TcpStream::connect(server.address).expect("connect");
        let req = format!(
            "PATCH /v1/uploads/{upload_id}?offset={} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Authorization: Bearer {token}\r\n\
             Content-Type: application/octet-stream\r\n\
             Transfer-Encoding: chunked\r\n\
             Connection: close\r\n\r\n\
             5\r\nextra\r\n",
            payload.len()
        );
        stream.write_all(req.as_bytes()).expect("write chunk");
        stream.flush().expect("flush chunk");
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(10));
            assert_eq!(
                std::fs::metadata(&stage).expect("stage meta").len(),
                payload.len() as u64,
                "stage file must never grow past size_bytes while an EOF chunk streams"
            );
        }
        drop(stream);
    }

    assert_eq!(
        std::fs::metadata(&stage).expect("stage meta").len(),
        payload.len() as u64,
        "stage file must not grow past size_bytes"
    );

    // Complete must still succeed with the intact stage file.
    let (status, completed) = post(
        server.address,
        &format!("/v1/uploads/{upload_id}/complete"),
        &json!({}),
        Some(&token),
    );
    assert_eq!(status, 200, "{completed}");
}

fn admin_token_of(value: &Value) -> String {
    access(value)
}

#[test]
fn pre_send_policy_checks_attachment_names_and_text_before_writing_the_stage() {
    let server = start();
    let token = access(&exchange(&server, "subject-a", "fixture-host"));
    let channel = create_channel(&server, &token);
    let channel_id = channel["channel_id"].as_str().unwrap();
    let session = create_session(
        &server,
        &token,
        channel_id,
        channel["agent_id"].as_str().unwrap(),
    );
    let session_id = session["session_id"].as_str().unwrap();
    let fixture = format!("AKIA{}", "S".repeat(16));
    let unsafe_bytes = format!("prefix\n{fixture}");
    let digest = format!("{:x}", Sha256::digest(unsafe_bytes.as_bytes()));
    let mut reservation = reservation_body(
        &uuid::Uuid::new_v4().to_string(),
        &uuid::Uuid::new_v4().to_string(),
        session_id,
        1,
        &format!("{fixture}.txt"),
        unsafe_bytes.len() as u64,
        &digest,
    );
    let (status, response) = reserve(&server, &token, channel_id, &reservation);
    assert_eq!(status, 422, "{response}");
    assert_eq!(
        response["error"]["details"]["location"]["field"],
        "attachment_name"
    );
    assert!(!response.to_string().contains(&fixture));
    let count: i64 = server
        .open_db()
        .query_row("SELECT count(*) FROM uploads", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);

    // Sniff the payload even when the proposed filename suggests binary data.
    reservation["name"] = json!("sample.bin");
    let (status, response) = reserve(&server, &token, channel_id, &reservation);
    assert_eq!(status, 201, "{response}");
    let upload_id = response["upload_id"].as_str().unwrap();
    for (bytes, rule) in [
        (&unsafe_bytes.as_bytes()[..8], "text-attachment-incomplete"),
        (unsafe_bytes.as_bytes(), "aws-access-key"),
    ] {
        let (status, response) = patch_chunk(server.address, &token, upload_id, 0, bytes).unwrap();
        assert_eq!(status, 422, "{response}");
        assert_eq!(response["error"]["code"], "content_policy_rejected");
        assert_eq!(response["error"]["details"]["rule_id"], rule);
        assert_eq!(
            response["error"]["details"]["location"]["attachment_index"],
            1
        );
        assert!(!response.to_string().contains(&fixture));
    }
    let offset: i64 = server
        .open_db()
        .query_row(
            "SELECT durable_offset FROM uploads WHERE upload_id = ?1",
            [upload_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(offset, 0);
    let path = server.database().parent().unwrap().to_owned();
    fn assert_absent(path: &std::path::Path, fixture: &[u8], upload_id: &str) {
        for entry in std::fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                assert_absent(&entry.path(), fixture, upload_id);
            } else if let Ok(bytes) = std::fs::read(entry.path()) {
                assert!(!entry.file_name().to_string_lossy().contains(upload_id));
                assert!(!bytes.windows(fixture.len()).any(|window| window == fixture));
            }
        }
    }
    assert_absent(&path, fixture.as_bytes(), upload_id);
    let (_, log) = server.stop_gracefully();
    assert!(!log.contains(&fixture));
}
