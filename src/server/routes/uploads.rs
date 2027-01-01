//! HTTP handlers for resumable attachment transport (F-029).
//!
//! Every handler takes the `AuthContext` from the tenant extractor and
//! re-checks authorisation in the writer transaction. The chunk route streams
//! its body to the stage file under a per-upload lock and enforces its own
//! 1 MiB cap (S5-R1); JSON routes keep the 128 KiB request and 64 KiB response
//! caps. The download route streams the blob and rechecks the token, device
//! grant and membership at least every 16 MiB or 30 s (S5-R8).

use crate::server::AppState;
use crate::server::Clock;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::http::writer_error_response;
use crate::server::uploads::{self, ReservationInput};
use crate::server::web::sessions::WebSession;
use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

async fn prepare_channel_dirs(data_dir: &FsPath, channel_id: &str) -> std::io::Result<()> {
    let (data_dir, channel_id) = (data_dir.to_path_buf(), channel_id.to_owned());
    tokio::task::spawn_blocking(move || uploads::prepare_channel_dirs(&data_dir, &channel_id))
        .await
        .unwrap_or_else(|_| Err(std::io::ErrorKind::Other.into()))
}

/// Reserve one manifest entry: `POST /v1/channels/{channel_id}/uploads`.
pub async fn create_upload(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(channel_id): Path<String>,
    payload: Result<axum::Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(axum::Json(value)) => value,
        Err(_) => return AuthError::InvalidPayload.into_response(),
    };
    let input = match parse_reservation(&value) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let data_dir = runtime
        .database
        .parent()
        .map(FsPath::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let disk = data_dir.clone();
    let headroom = tokio::task::spawn_blocking(move || uploads::headroom(&disk))
        .await
        .unwrap_or_default();
    if let Some(headroom) = headroom
        && uploads::headroom_alerts(headroom)
    {
        tracing::warn!("attachment storage is above the pilot alert threshold");
    }
    let recheck_context = context.clone();
    let receiver = match runtime.writer.try_reserve_upload(
        context,
        channel_id.clone(),
        input,
        headroom,
        state.disk_refuse_percent(),
    ) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(result)) => {
            if result.reset_stage {
                // The reservation restarted at zero, so stale bytes left by the
                // previous attempt must not be trusted. The lock serialises this
                // with a concurrent chunk; re-reading under it ensures a chunk
                // that committed after the reset is not discarded.
                let _guard = state.upload_locks().lock(&result.upload_id).await;
                let unchanged = matches!(
                    read_status(
                        &runtime.readers,
                        recheck_context,
                        result.upload_id.clone()
                    )
                    .await,
                    Ok(status) if status.offset == result.offset
                );
                if unchanged {
                    remove_stage(&data_dir, &channel_id, &result.upload_id).await;
                }
            }
            (
                StatusCode::CREATED,
                axum::Json(json!({
                    "upload_id": result.upload_id,
                    "offset": result.offset,
                    "size_bytes": result.size_bytes,
                    "sha256": result.sha256,
                    "state": result.state,
                    "expires_at": result.expires_at,
                    "blob_id": result.blob_id,
                })),
            )
                .into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// Whether the upload is still open and continues at this offset.
fn takes_chunk(status: &uploads::UploadStatus, offset: u64) -> Result<(), AuthError> {
    match status.state.as_str() {
        "complete" => Err(AuthError::UploadNotComplete),
        "expired" => Err(AuthError::UploadExpired),
        "cancelled" | "failed" => Err(AuthError::NotFound),
        _ if offset != status.offset => Err(AuthError::UploadOffsetMismatch {
            offset: status.offset,
        }),
        // Reject chunks once all declared bytes are already durable (3SM38-02).
        _ if status.offset >= status.size_bytes => Err(AuthError::UploadSizeMismatch),
        _ => Ok(()),
    }
}

/// Bring everything to the disk. The error of the last write is told only by
/// `flush`; `sync_all` alone would hide it.
async fn finish_writes(file: &mut tokio::fs::File) -> std::io::Result<()> {
    tokio::io::AsyncWriteExt::flush(file).await?;
    file.sync_all().await
}

/// Append one chunk: `PATCH /v1/uploads/{upload_id}?offset=N`.
pub async fn upload_chunk(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(upload_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let Some(offset) = query
        .get("offset")
        .and_then(|value| value.parse::<u64>().ok())
    else {
        return AuthError::InvalidPayload.into_response();
    };
    // Refuse a declared body over the route's own 1 MiB cap before any stage
    // write. The per-route tower limit is a backstop for an undeclared body.
    let declared_length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if let Some(length) = declared_length
        && length > uploads::MAX_CHUNK_BYTES as u64
    {
        return AuthError::RequestTooLarge.into_response();
    }

    let data_dir = data_dir(&runtime.database);
    let status =
        match read_growing(&state, &runtime.readers, context.clone(), upload_id.clone()).await {
            Ok(status) => status,
            Err(error) => return error.into_response(),
        };
    if let Err(error) = takes_chunk(&status, offset) {
        return error.into_response();
    }
    if let Some(length) = declared_length
        && status.offset.saturating_add(length) > status.size_bytes
    {
        return AuthError::UploadSizeMismatch.into_response();
    }
    let guard = state.upload_locks().lock(&upload_id).await;

    // Re-read under the lock: another request may have advanced the offset or
    // ended the upload since. Opening the stage of an ended upload would leave
    // a file that no sweep removes.
    let status =
        match read_growing(&state, &runtime.readers, context.clone(), upload_id.clone()).await {
            Ok(status) => status,
            Err(error) => return error.into_response(),
        };
    if let Err(error) = takes_chunk(&status, offset) {
        return error.into_response();
    }
    if let Some(length) = declared_length
        && status.offset.saturating_add(length) > status.size_bytes
    {
        return AuthError::UploadSizeMismatch.into_response();
    }

    let mut body = request.into_body();
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return AuthError::InvalidPayload.into_response();
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        let end = bytes.len().saturating_add(data.len());
        if end > uploads::MAX_CHUNK_BYTES {
            return AuthError::RequestTooLarge.into_response();
        }
        if status.offset.saturating_add(end as u64) > status.size_bytes {
            return AuthError::UploadSizeMismatch.into_response();
        }
        bytes.extend_from_slice(&data);
    }
    let written = bytes.len() as u64;
    if written == 0 {
        return AuthError::InvalidPayload.into_response();
    }
    let channel = status.channel_id.clone();
    let org = context.org.org_id.clone();
    let policy = match runtime
        .read(move |connection| {
            crate::server::content_policy::channel_policy(connection, &org, &channel)
        })
        .await
    {
        Ok(policy) => policy,
        Err(error) => return error.into_response(),
    };
    if let Err(violation) = policy.attachment_chunk(
        &status.name,
        &bytes,
        status.manifest_index,
        offset,
        status.size_bytes,
    ) {
        return AuthError::from(violation).into_response();
    }
    if let Err(error) = prepare_channel_dirs(&data_dir, &status.channel_id).await {
        tracing::error!(error = %error, "attachment directory could not be prepared");
        return AuthError::Internal.into_response();
    }

    let stage = uploads::stage_path(&data_dir, &status.channel_id, &upload_id);
    let mut file = match tokio::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&stage)
        .await
    {
        Ok(file) => file,
        Err(error) => {
            tracing::error!(error = %error, "upload stage could not be opened");
            return AuthError::Internal.into_response();
        }
    };
    // Discard bytes left by a crash: the database offset is authoritative.
    if let Err(error) = file.set_len(status.offset).await {
        tracing::error!(error = %error, "upload stage could not be truncated");
        return AuthError::Internal.into_response();
    }
    if let Err(error) = file.seek(std::io::SeekFrom::Start(status.offset)).await {
        tracing::error!(error = %error, "upload stage could not be positioned");
        return AuthError::Internal.into_response();
    }

    if let Err(error) = tokio::io::AsyncWriteExt::write_all(&mut file, &bytes).await {
        tracing::error!(error = %error, "upload stage could not be written");
        let _ = file.set_len(status.offset).await;
        return AuthError::Internal.into_response();
    }
    if let Err(error) = finish_writes(&mut file).await {
        tracing::error!(error = %error, "upload stage could not be synced");
        let _ = file.set_len(status.offset).await;
        return AuthError::Internal.into_response();
    }
    drop(file);

    let receiver =
        match runtime
            .writer
            .try_commit_upload_chunk(context, upload_id.clone(), offset, written)
        {
            Ok(receiver) => receiver,
            Err(error) => {
                truncate_stage(&data_dir, &status.channel_id, &upload_id, status.offset).await;
                return writer_error_response(error);
            }
        };
    // The commit is queued and will happen, whether or not this request is still
    // waited for. The lock is kept until then, or the next request would take
    // the old offset for the current one and cut the file back to it.
    settle(async move {
        let _guard = guard;
        match receiver.await {
            Ok(Ok(end)) => {
                axum::Json(json!({"upload_id": upload_id, "offset": end})).into_response()
            }
            Ok(Err(error)) => {
                truncate_stage(&data_dir, &status.channel_id, &upload_id, status.offset).await;
                error.into_response()
            }
            Err(_) => {
                truncate_stage(&data_dir, &status.channel_id, &upload_id, status.offset).await;
                AuthError::Internal.into_response()
            }
        }
    })
    .await
}

/// Finish a step that must not stop halfway when its request times out or its
/// caller goes away.
async fn settle(step: impl std::future::Future<Output = Response> + Send + 'static) -> Response {
    tokio::spawn(step)
        .await
        .unwrap_or_else(|_| AuthError::Internal.into_response())
}

/// Repair a lost chunk response: `GET /v1/uploads/{upload_id}`.
pub async fn upload_status(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(upload_id): Path<String>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    match read_status(&runtime.readers, context, upload_id).await {
        Ok(status) => axum::Json(json!({
            "upload_id": status.upload_id,
            "channel_id": status.channel_id,
            "offset": status.offset,
            "size_bytes": status.size_bytes,
            "sha256": status.sha256,
            "state": status.state,
            "expires_at": status.expires_at,
        }))
        .into_response(),
        Err(error) => error.into_response(),
    }
}

/// Verify, rename and commit one staged upload:
/// `POST /v1/uploads/{upload_id}/complete`.
pub async fn complete_upload(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(upload_id): Path<String>,
) -> Response {
    settle(complete(state, context, upload_id)).await
}

async fn complete(state: AppState, context: AuthContext, upload_id: String) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    if uuid::Uuid::parse_str(&upload_id).is_err() {
        return AuthError::NotFound.into_response();
    }
    let data_dir = data_dir(&runtime.database);
    let _guard = state.upload_locks().lock(&upload_id).await;

    let status =
        match read_growing(&state, &runtime.readers, context.clone(), upload_id.clone()).await {
            Ok(status) => status,
            Err(error) => return error.into_response(),
        };
    if status.state == "expired" {
        return AuthError::UploadExpired.into_response();
    }
    if status.state == "cancelled" || status.state == "failed" {
        return AuthError::NotFound.into_response();
    }
    if status.state == "complete" {
        // Idempotent: the writer returns the committed blob without a rename.
        let receiver = match runtime.writer.try_complete_upload(
            context,
            upload_id,
            uuid::Uuid::new_v4().to_string(),
        ) {
            Ok(receiver) => receiver,
            Err(error) => return writer_error_response(error),
        };
        return match receiver.await {
            Ok(Ok(result)) => complete_json(&result).into_response(),
            Ok(Err(error)) => error.into_response(),
            Err(_) => AuthError::Internal.into_response(),
        };
    }

    // Asked too early. The bytes sent so far are good, so keep them.
    if status.offset != status.size_bytes {
        return AuthError::UploadSizeMismatch.into_response();
    }
    let stage = uploads::stage_path(&data_dir, &status.channel_id, &upload_id);
    let blob_id = uuid::Uuid::new_v4().to_string();
    let blob = uploads::blob_path(&data_dir, &status.channel_id, &blob_id);
    // A zero-byte upload completes without ever sending a chunk, so the channel
    // directories may not exist yet; create them before the empty stage write
    // and the rename.
    if let Err(error) = prepare_channel_dirs(&data_dir, &status.channel_id).await {
        tracing::error!(error = %error, "attachment directory could not be prepared");
        return AuthError::Internal.into_response();
    }
    let expected_size = status.size_bytes;
    let expected_sha = status.sha256.clone();
    if expected_size == 0
        && tokio::fs::metadata(&stage).await.is_err()
        && let Err(error) = tokio::fs::write(&stage, b"").await
    {
        tracing::error!(error = %error, "empty upload stage could not be created");
        return AuthError::Internal.into_response();
    }
    let stage_for_task = stage.clone();
    let blob_for_task = blob.clone();
    let verified = tokio::task::spawn_blocking(move || {
        verify_and_rename(
            &stage_for_task,
            &blob_for_task,
            expected_size,
            &expected_sha,
        )
    })
    .await;
    match verified {
        Ok(Ok(())) => {}
        Ok(Err(VerifyFailure::Size)) => {
            remove_stage(&data_dir, &status.channel_id, &upload_id).await;
            if let Err(error) = discard(
                &runtime,
                context.clone(),
                upload_id.clone(),
                uploads::Discard::Failed,
            )
            .await
            {
                return error.into_response();
            }
            return AuthError::UploadSizeMismatch.into_response();
        }
        Ok(Err(VerifyFailure::Digest)) => {
            remove_stage(&data_dir, &status.channel_id, &upload_id).await;
            if let Err(error) = discard(
                &runtime,
                context.clone(),
                upload_id.clone(),
                uploads::Discard::Failed,
            )
            .await
            {
                return error.into_response();
            }
            return AuthError::UploadDigestMismatch.into_response();
        }
        Ok(Err(VerifyFailure::Missing)) => {
            // A crash fell between the rename and the commit, so the row says
            // every byte is here but the stage is gone. Only starting the file
            // again gets past that; the sweep reclaims the unreferenced blob.
            let ended = discard(
                &runtime,
                context.clone(),
                upload_id.clone(),
                uploads::Discard::Expired,
            );
            return match ended.await {
                Ok(()) => AuthError::UploadExpired.into_response(),
                Err(error) => error.into_response(),
            };
        }
        Ok(Err(VerifyFailure::Io)) | Err(_) => return AuthError::Internal.into_response(),
    }

    // Until the commit, the stage is what a retry needs: put it back if the
    // database does not end up naming the blob.
    let restore = async || {
        let committed = read_status(&runtime.readers, context.clone(), upload_id.clone())
            .await
            .map(|status| status.state == "complete");
        if matches!(committed, Ok(false))
            && let Err(error) = tokio::fs::rename(&blob, &stage).await
        {
            tracing::error!(error = %error, "upload stage could not be restored");
        }
    };
    let receiver = match runtime.writer.try_complete_upload(
        context.clone(),
        upload_id.clone(),
        blob_id.clone(),
    ) {
        Ok(receiver) => receiver,
        Err(error) => {
            restore().await;
            return writer_error_response(error);
        }
    };
    match receiver.await {
        Ok(Ok(result)) => complete_json(&result).into_response(),
        Ok(Err(error)) => {
            restore().await;
            error.into_response()
        }
        Err(_) => {
            restore().await;
            AuthError::Internal.into_response()
        }
    }
}

/// Cancel one upload: `DELETE /v1/uploads/{upload_id}`.
pub async fn cancel_upload(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    Path(upload_id): Path<String>,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    if uuid::Uuid::parse_str(&upload_id).is_err() {
        return AuthError::NotFound.into_response();
    }
    let data_dir = data_dir(&runtime.database);
    let _guard = state.upload_locks().lock(&upload_id).await;
    let status = match read_status(&runtime.readers, context.clone(), upload_id.clone()).await {
        Ok(status) => status,
        Err(error) => return error.into_response(),
    };
    let receiver = match runtime.writer.try_cancel_upload(context, upload_id.clone()) {
        Ok(receiver) => receiver,
        Err(error) => return writer_error_response(error),
    };
    match receiver.await {
        Ok(Ok(cancelled)) => {
            if cancelled.remove_stage {
                remove_stage(&data_dir, &status.channel_id, &upload_id).await;
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => AuthError::Internal.into_response(),
    }
}

/// Stream one committed attachment:
/// `GET /v1/channels/{channel_id}/messages/{message_id}/attachments/{index}`.
pub async fn download_attachment(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    session: Option<Extension<WebSession>>,
    Path((channel_id, message_id, attachment_index)): Path<(String, String, i64)>,
    headers: HeaderMap,
) -> Response {
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    if !crate::server::is_uuid(&channel_id) {
        return AuthError::NotFound.into_response();
    }
    // Register the purge drain guard BEFORE authorizing against SQLite or
    // opening the blob file so a concurrent purge cannot pass `draining`
    // while this handler already holds or is opening an unlinked inode
    // (3SM38-01).
    let download_guard = state.downloads().begin(&channel_id);
    let readers = runtime.readers.clone();
    let record = {
        let context = context.clone();
        let channel_id = channel_id.clone();
        let message_id = message_id.clone();
        tokio::task::spawn_blocking(move || {
            let connection = readers.get().map_err(|_| AuthError::Internal)?;
            uploads::download_record(
                &connection,
                &context,
                &channel_id,
                &message_id,
                attachment_index,
            )
        })
        .await
    };
    let record = match record {
        Ok(Ok(record)) => record,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => return AuthError::Internal.into_response(),
    };

    let data_dir = data_dir(&runtime.database);
    let path = uploads::blob_path(&data_dir, &record.channel_id, &record.blob_id);
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(_) => {
            tracing::error!("a committed attachment blob is missing");
            return AuthError::Internal.into_response();
        }
    };
    let size = match file.metadata().await {
        Ok(metadata) => metadata.len(),
        Err(_) => return AuthError::Internal.into_response(),
    };
    if size != record.size_bytes {
        tracing::error!("a committed attachment blob does not match its row");
        return AuthError::Internal.into_response();
    }

    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let (status, start, end) = match range {
        None => (StatusCode::OK, 0u64, size.saturating_sub(1)),
        Some(value) => match uploads::parse_range(value, size) {
            Some(Some((start, end))) => (StatusCode::PARTIAL_CONTENT, start, end),
            _ => {
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, format!("bytes */{size}"))],
                )
                    .into_response();
            }
        },
    };
    let length = if size == 0 { 0 } else { end - start + 1 };

    let mut file = file;
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return AuthError::Internal.into_response();
    }
    let stream = download_stream(
        file,
        length,
        context,
        session.map(|Extension(session)| session.session_hash),
        runtime.readers.clone(),
        record.channel_id.clone(),
        record.agent_id,
        state.clock(),
        download_guard,
    );
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        header::HeaderValue::from_str(&length.to_string()).expect("content length"),
    );
    headers.insert(
        header::ACCEPT_RANGES,
        header::HeaderValue::from_static("bytes"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    // A browser must save the file, never open it as a page of this site. The
    // name is the one stored with the message, limited to plain characters.
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CONTENT_DISPOSITION, disposition(&record.name));
    if status == StatusCode::PARTIAL_CONTENT {
        headers.insert(
            header::CONTENT_RANGE,
            header::HeaderValue::from_str(&format!("bytes {start}-{end}/{size}"))
                .expect("content range"),
        );
    }
    response
}

/// `Content-Disposition` for one attachment. Characters with a meaning in the
/// header are replaced; other alphabets go in the encoded form.
fn disposition(name: &str) -> header::HeaderValue {
    // Characters that change the direction of text can hide the real ending.
    let name: String = name
        .chars()
        .filter(|character| !crate::server::sessions::is_bidi_control(*character))
        .collect();
    let plain: String = name
        .chars()
        .map(|character| match character {
            '"' | '\\' | '%' => '_',
            character if character.is_ascii_graphic() || character == ' ' => character,
            _ => '_',
        })
        .collect();
    let mut value = format!("attachment; filename=\"{plain}\"");
    if plain != name {
        value.push_str("; filename*=UTF-8''");
        for byte in name.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') {
                value.push(byte as char);
            } else {
                value.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    header::HeaderValue::from_str(&value)
        .unwrap_or_else(|_| header::HeaderValue::from_static("attachment"))
}

/// The recheck cadence of an open download: 16 MiB or 30 s, whichever first.
struct DownloadState {
    file: tokio::fs::File,
    remaining: u64,
    read: u64,
    next_check: u64,
    last_check: Instant,
    context: AuthContext,
    /// Set for a browser, whose session is checked instead of a token.
    web_session: Option<[u8; 32]>,
    readers: crate::server::db::Readers,
    channel_id: String,
    agent_id: String,
    clock: Arc<dyn Clock>,
    /// Keeps the per-channel open-stream count honest until the body is done.
    _guard: crate::server::DownloadGuard,
}

#[allow(clippy::too_many_arguments)] // One stream needs the file, auth, database and drain guard.
fn download_stream(
    file: tokio::fs::File,
    length: u64,
    context: AuthContext,
    web_session: Option<[u8; 32]>,
    readers: crate::server::db::Readers,
    channel_id: String,
    agent_id: String,
    clock: Arc<dyn Clock>,
    guard: crate::server::DownloadGuard,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    let mut state = DownloadState {
        file,
        remaining: length,
        read: 0,
        next_check: uploads::RECHECK_BYTES,
        last_check: Instant::now(),
        context,
        web_session,
        readers,
        channel_id,
        agent_id,
        clock,
        _guard: guard,
    };
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        while let Some(piece) = state.next().await {
            if hand_over(&sender, piece, uploads::RECHECK_INTERVAL, || {
                state.recheck()
            })
            .await
            .is_err()
            {
                return;
            }
        }
    });
    stream::unfold((receiver, length), |(mut receiver, left)| async move {
        if left == 0 {
            return None;
        }
        match receiver.recv().await {
            Some(Ok(piece)) => {
                let left = left.saturating_sub(piece.len() as u64);
                Some((Ok(piece), (receiver, left)))
            }
            // Without an error the reader could take a part for the whole.
            Some(Err(error)) => Some((Err(error), (receiver, 0))),
            None => Some((
                Err(std::io::Error::other("the download was ended")),
                (receiver, 0),
            )),
        }
    })
}

type Piece = Result<Bytes, std::io::Error>;

/// How often a reader that takes nothing is waited for, each time as long as an
/// access check stays good.
const PATIENCE: usize = 4;

/// Give one piece to the connection. A reader that stands still loses the
/// download when it loses access, and after a while in any case: the file stays
/// open meanwhile and a purge of the channel waits for it.
async fn hand_over<F, C>(
    sender: &tokio::sync::mpsc::Sender<Piece>,
    piece: Piece,
    interval: Duration,
    mut recheck: F,
) -> Result<(), ()>
where
    F: FnMut() -> C,
    C: Future<Output = Result<(), std::io::Error>>,
{
    for _ in 0..PATIENCE {
        match tokio::time::timeout(interval, sender.reserve()).await {
            Ok(Ok(place)) => {
                place.send(piece);
                return Ok(());
            }
            Ok(Err(_)) => return Err(()),
            Err(_) => recheck().await.map_err(|_| ())?,
        }
    }
    Err(())
}

impl DownloadState {
    /// Whether the caller may still read this channel.
    fn recheck(&self) -> impl Future<Output = Result<(), std::io::Error>> + use<> {
        let readers = self.readers.clone();
        let context = self.context.clone();
        let web_session = self.web_session;
        let channel_id = self.channel_id.clone();
        let agent_id = self.agent_id.clone();
        let now = self.clock.now();
        async move {
            tokio::task::spawn_blocking(move || {
                let connection = readers
                    .get()
                    .map_err(|_| std::io::Error::other("download recheck reader"))?;
                uploads::recheck_stream(
                    &connection,
                    &context,
                    web_session.as_ref(),
                    &channel_id,
                    &agent_id,
                    now,
                )
                .map_err(|_| std::io::Error::other("authorisation recheck failed"))
            })
            .await
            .unwrap_or_else(|_| Err(std::io::Error::other("authorisation recheck failed")))
        }
    }

    async fn next(&mut self) -> Option<Piece> {
        if self.remaining == 0 {
            return None;
        }
        if self.read >= self.next_check || self.last_check.elapsed() >= uploads::RECHECK_INTERVAL {
            if self.recheck().await.is_err() {
                self.remaining = 0;
                return Some(Err(std::io::Error::other("download authorisation revoked")));
            }
            self.next_check = self.read + uploads::RECHECK_BYTES;
            self.last_check = Instant::now();
        }
        let want = self.remaining.min(uploads::DOWNLOAD_CHUNK_BYTES as u64) as usize;
        let mut buffer = vec![0u8; want];
        match self.file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(read) => {
                self.remaining = self.remaining.saturating_sub(read as u64);
                self.read = self.read.saturating_add(read as u64);
                buffer.truncate(read);
                Some(Ok(Bytes::from(buffer)))
            }
            Err(error) => {
                self.remaining = 0;
                Some(Err(error))
            }
        }
    }
}

enum VerifyFailure {
    Size,
    Digest,
    Missing,
    Io,
}

/// Verify the staged length and digest, fsync, rename into `files/` on the same
/// filesystem and fsync the parent directory. Runs on a blocking task, never in
/// a transaction.
fn verify_and_rename(
    stage: &FsPath,
    blob: &FsPath,
    expected_size: u64,
    expected_sha: &str,
) -> Result<(), VerifyFailure> {
    let mut file = std::fs::File::open(stage).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => VerifyFailure::Missing,
        _ => VerifyFailure::Io,
    })?;
    let length = file.metadata().map_err(|_| VerifyFailure::Io)?.len();
    if length != expected_size {
        return Err(VerifyFailure::Size);
    }
    let (hashed, sha256) = uploads::hash_reader(&mut file).map_err(|_| VerifyFailure::Io)?;
    if hashed != expected_size || sha256 != expected_sha {
        return Err(VerifyFailure::Digest);
    }
    // The grace period for a file without a record counts from here.
    let _ = std::fs::OpenOptions::new()
        .write(true)
        .open(stage)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()));
    file.sync_all().map_err(|_| VerifyFailure::Io)?;
    drop(file);
    std::fs::rename(stage, blob).map_err(|_| VerifyFailure::Io)?;
    if let Some(parent) = blob.parent()
        && fsync_dir(parent).is_err()
    {
        let _ = std::fs::rename(blob, stage);
        return Err(VerifyFailure::Io);
    }
    Ok(())
}

#[cfg(unix)]
fn fsync_dir(path: &FsPath) -> std::io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn fsync_dir(_path: &FsPath) -> std::io::Result<()> {
    Ok(())
}

async fn read_status(
    readers: &crate::server::db::Readers,
    context: AuthContext,
    upload_id: String,
) -> Result<uploads::UploadStatus, AuthError> {
    let readers = readers.clone();
    tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        uploads::status(&connection, &context, &upload_id)
    })
    .await
    .map_err(|_| AuthError::Internal)?
}

/// The state of an upload whose file is about to change.
async fn read_growing(
    state: &AppState,
    readers: &crate::server::db::Readers,
    context: AuthContext,
    upload_id: String,
) -> Result<uploads::UploadStatus, AuthError> {
    let now = state.clock().now();
    let readers = readers.clone();
    tokio::task::spawn_blocking(move || {
        let connection = readers.get().map_err(|_| AuthError::Internal)?;
        uploads::growing(&connection, &context, &upload_id, now)
    })
    .await
    .map_err(|_| AuthError::Internal)?
}

async fn discard(
    runtime: &crate::server::AuthRuntime,
    context: AuthContext,
    upload_id: String,
    reason: uploads::Discard,
) -> Result<(), AuthError> {
    let receiver = runtime
        .writer
        .try_discard_upload(context, upload_id, reason)
        .map_err(|_| AuthError::Internal)?;
    receiver.await.map_err(|_| AuthError::Internal)?
}

async fn truncate_stage(data_dir: &FsPath, channel_id: &str, upload_id: &str, offset: u64) {
    let stage = uploads::stage_path(data_dir, channel_id, upload_id);
    if let Ok(file) = tokio::fs::OpenOptions::new().write(true).open(&stage).await {
        let _ = file.set_len(offset).await;
    }
}

async fn remove_stage(data_dir: &FsPath, channel_id: &str, upload_id: &str) {
    let stage = uploads::stage_path(data_dir, channel_id, upload_id);
    let _ = tokio::fs::remove_file(&stage).await;
}

fn complete_json(result: &uploads::CompleteResult) -> axum::Json<Value> {
    axum::Json(json!({
        "upload_id": result.upload_id,
        "blob_id": result.blob_id,
        "size_bytes": result.size_bytes,
        "sha256": result.sha256,
    }))
}

fn data_dir(database: &FsPath) -> PathBuf {
    database
        .parent()
        .map(FsPath::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn parse_reservation(value: &Value) -> Result<ReservationInput, AuthError> {
    let object = value.as_object().ok_or(AuthError::InvalidPayload)?;
    let allowed = [
        "operation_id",
        "message_id",
        "generation",
        "session_id",
        "manifest_index",
        "name",
        "size_bytes",
        "sha256",
    ];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(AuthError::InvalidPayload);
    }
    let field = |name: &str| -> Result<String, AuthError> {
        object
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(AuthError::InvalidPayload)
    };
    let input = ReservationInput {
        operation_id: field("operation_id")?,
        message_id: field("message_id")?,
        generation: object
            .get("generation")
            .and_then(Value::as_i64)
            .ok_or(AuthError::InvalidPayload)?,
        session_id: field("session_id")?,
        manifest_index: object
            .get("manifest_index")
            .and_then(Value::as_i64)
            .ok_or(AuthError::InvalidPayload)?,
        name: field("name")?,
        size_bytes: object
            .get("size_bytes")
            .and_then(Value::as_u64)
            .ok_or(AuthError::InvalidPayload)?,
        sha256: field("sha256")?,
    };
    uploads::validate_reservation(&input)?;
    Ok(input)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::{AuthContext, Extension, HeaderMap, Path, State, download_attachment};
    use super::{
        AuthError, Bytes, PATIENCE, disposition, finish_writes, hand_over, settle, takes_chunk,
    };
    use crate::server::uploads::{self, UploadLocks};
    #[cfg(unix)]
    use crate::server::{AppState, AuthRuntime, SystemClock};
    use axum::response::IntoResponse;
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn a_chunk_that_was_not_written_is_an_error() {
        let directory = tempfile::tempdir().expect("folder");
        let path = directory.path().join("stage");
        std::fs::write(&path, b"").expect("stage");
        // Open for reading only: the disk refuses the write, as a full one does.
        let mut file = tokio::fs::File::open(&path).await.expect("open");
        // tokio writes in the background and tells the error afterwards.
        let _ = tokio::io::AsyncWriteExt::write_all(&mut file, b"synthetic").await;
        assert!(finish_writes(&mut file).await.is_err());
    }

    #[tokio::test]
    async fn a_request_that_timed_out_keeps_its_upload_until_the_writer_answered() {
        let locks = Arc::new(UploadLocks::new());
        let guard = locks.lock("upload").await;
        let (written, answer) = tokio::sync::oneshot::channel::<()>();
        let step = settle(async move {
            let _guard = guard;
            let _ = answer.await;
            axum::http::StatusCode::OK.into_response()
        });
        // The HTTP timeout drops the handler while its commit is still queued.
        assert!(
            tokio::time::timeout(Duration::from_millis(20), step)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), locks.lock("upload"))
                .await
                .is_err(),
            "a retry must not read the old offset"
        );
        written.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), locks.lock("upload"))
            .await
            .expect("free once the commit is settled");
    }

    #[tokio::test]
    async fn a_reader_that_stands_still_does_not_keep_its_download() {
        let interval = Duration::from_millis(20);
        let piece = || Ok(Bytes::from_static(b"synthetic"));
        let checks = std::cell::Cell::new(0);
        let check = |allowed: bool| {
            checks.set(checks.get() + 1);
            async move { allowed.then_some(()).ok_or(std::io::Error::other("gone")) }
        };
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        assert!(
            hand_over(&sender, piece(), interval, || check(true))
                .await
                .is_ok()
        );
        assert_eq!(checks.get(), 0);
        // Nobody takes the first piece: access is lost, or time runs out.
        assert!(
            hand_over(&sender, piece(), interval, || check(false))
                .await
                .is_err()
        );
        assert_eq!(checks.replace(0), 1);
        assert!(
            hand_over(&sender, piece(), interval, || check(true))
                .await
                .is_err()
        );
        assert_eq!(checks.replace(0), PATIENCE);
        // One that is only slow gets it all.
        let slow = async {
            tokio::time::sleep(interval * 2).await;
            assert!(receiver.recv().await.is_some());
        };
        let (given, ()) = tokio::join!(hand_over(&sender, piece(), interval, || check(true)), slow);
        assert!(given.is_ok());
        drop(receiver);
        assert!(
            hand_over(&sender, piece(), interval, || check(true))
                .await
                .is_err()
        );
    }

    #[test]
    fn a_file_name_cannot_change_the_header() {
        let value = |name: &str| disposition(name).to_str().unwrap().to_owned();
        assert_eq!(value("a b.txt"), "attachment; filename=\"a b.txt\"");
        assert_eq!(
            value("x\"; é\r\n"),
            "attachment; filename=\"x_; ___\"; filename*=UTF-8''x%22%3B%20%C3%A9%0D%0A"
        );
        let hidden = "report\u{202e}fdp.sh\u{202c}";
        assert_eq!(value(hidden), "attachment; filename=\"reportfdp.sh\"");
    }

    #[test]
    fn takes_chunk_rejects_offset_at_or_past_size_bytes() {
        let status = uploads::UploadStatus {
            upload_id: uuid::Uuid::new_v4().to_string(),
            channel_id: uuid::Uuid::new_v4().to_string(),
            state: "uploading".to_owned(),
            name: "fixture.bin".to_owned(),
            manifest_index: 1,
            offset: 10,
            size_bytes: 10,
            sha256: "0".repeat(64),
            expires_at: "2099-01-01T00:00:00Z".to_owned(),
        };
        assert_eq!(
            takes_chunk(&status, 10).unwrap_err(),
            AuthError::UploadSizeMismatch
        );
        let zero = uploads::UploadStatus {
            state: "reserved".to_owned(),
            offset: 0,
            size_bytes: 0,
            ..status
        };
        assert_eq!(
            takes_chunk(&zero, 0).unwrap_err(),
            AuthError::UploadSizeMismatch
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_attachment_registers_download_guard_before_file_open() {
        let dir = tempfile::tempdir().expect("dir");
        let db_path = dir.path().join(crate::server::fs::DATABASE_FILE);
        let mut conn = crate::server::db::open_plain(&db_path).expect("db");
        crate::server::migrate::run(&mut conn).expect("migrate");

        let org_id = uuid::Uuid::new_v4().to_string();
        let account_id = uuid::Uuid::new_v4().to_string();
        let device_id = uuid::Uuid::new_v4().to_string();
        let channel_id = uuid::Uuid::new_v4().to_string();
        let agent_id = uuid::Uuid::new_v4().to_string();
        let msg_id = uuid::Uuid::new_v4().to_string();
        let blob_id = uuid::Uuid::new_v4().to_string();
        let now = "2026-01-01T00:00:00Z";

        conn.execute(
            "INSERT INTO organisations (org_id, name, created_at)
             VALUES (?1, 'org', ?2)",
            rusqlite::params![&org_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
             VALUES (?1, 'local', 'alice', 'alice', ?2, ?2)",
            rusqlite::params![&account_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO devices (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
             VALUES (?1, ?2, 'host', ?3, ?3, ?3)",
            rusqlite::params![&device_id, &account_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO org_memberships (org_id, account_id, role, kind, state, created_at, updated_at)
             VALUES (?1, ?2, 'admin', 'human', 'active', ?3, ?3)",
            rusqlite::params![&org_id, &account_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channels
             (channel_id, org_id, name, display_name, head_seq, generation, created_at)
             VALUES (?1, ?2, 'c', 'C', 1, 1, ?3)",
            rusqlite::params![&channel_id, &org_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
             VALUES (?1, ?2, ?3, 'active', ?4)",
            rusqlite::params![&agent_id, &channel_id, &account_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channel_memberships
             (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state, joined_at)
             VALUES (?1, ?2, ?3, ?4, 'admin', 1, 'active', ?5)",
            rusqlite::params![&channel_id, &agent_id, &account_id, &device_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body, created_at)
             VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, '', 'hi', ?4)",
            rusqlite::params![&channel_id, &msg_id, &agent_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_receipts
             (channel_id, sender_agent_id, operation_id, message_id, seq, digest, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)",
            rusqlite::params![
                &channel_id,
                &agent_id,
                uuid::Uuid::new_v4().to_string(),
                &msg_id,
                "0".repeat(64),
                now
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
             VALUES (?1, ?2, 4, ?3, ?4)",
            rusqlite::params![&blob_id, &channel_id, "0".repeat(64), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_attachments
             (channel_id, message_id, attachment_index, blob_id, name, size_bytes, sha256, created_at)
             VALUES (?1, ?2, 1, ?3, 'a.txt', 4, ?4, ?5)",
            rusqlite::params![&channel_id, &msg_id, &blob_id, "0".repeat(64), now],
        )
        .unwrap();
        drop(conn);

        // Place a FIFO at the blob path so `File::open` blocks deterministically
        // after `download_record` succeeds and before `download_stream` is built.
        let blob = uploads::blob_path(dir.path(), &channel_id, &blob_id);
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        let c_blob = std::ffi::CString::new(blob.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_blob.as_ptr(), 0o600) }, 0);

        let clock = Arc::new(SystemClock);
        let writer_conn = crate::server::db::open_writer(&db_path).expect("writer db");
        let writer = crate::server::db::Writer::start(
            writer_conn,
            16,
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            clock.clone(),
            crate::server::config::LifecycleConfig::default(),
            None,
        )
        .expect("writer");
        let readers = crate::server::db::Readers::new(db_path.clone());
        let state = AppState::new(
            "127.0.0.1:0".parse().unwrap(),
            crate::server::migrate::SCHEMA_VERSION,
            clock,
        );
        state.set_auth(AuthRuntime {
            config: crate::server::AuthConfig::default(),
            writer: writer.client(),
            reader: Arc::new(crate::server::auth::DbAccessTokenReader::new(
                readers.clone(),
            )),
            database: db_path,
            readers,
            lifecycle: crate::server::config::LifecycleConfig::default(),
            public_origin: None,
        });
        let auth = AuthContext {
            org: crate::server::context::OrgContext {
                org_id: org_id.clone(),
                name: "org".into(),
                role: crate::server::context::OrgRole::Admin,
                kind: crate::server::context::OrgKind::Human,
            },
            account_id,
            device_id,
            credential_id: uuid::Uuid::new_v4().to_string(),
            token_hash: None,
            expires_at: "2099-01-01T00:00:00Z".into(),
        };

        let task_state = state.clone();
        let task_channel = channel_id.clone();
        let handle = tokio::spawn(async move {
            download_attachment(
                State(task_state),
                Extension(auth),
                None,
                Path((task_channel, msg_id, 1)),
                HeaderMap::new(),
            )
            .await
        });

        // 3SM38-01: While `download_attachment` is in `download_record` /
        // blocked in `File::open` on the FIFO, `state.downloads().count(&channel_id)`
        // MUST already be 1 so a concurrent purge cannot pass `draining`.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        while state.downloads().count(&channel_id) == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let observed_during_open = state.downloads().count(&channel_id);

        // Retry `O_WRONLY | O_NONBLOCK` until the handler enters `File::open`
        // (and unblocks it) or finishes, so Tokio's blocking pool can never
        // stay wedged in `open(2)` regardless of scheduling order or assertion
        // outcome.
        let unblock_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut _unblock = None;
        while !handle.is_finished() && tokio::time::Instant::now() < unblock_deadline {
            use std::os::unix::fs::OpenOptionsExt;
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&blob)
            {
                Ok(file) => {
                    _unblock = Some(file);
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
            }
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), handle).await;
        let _ = writer.shutdown(std::time::Duration::from_secs(2));
        assert_eq!(
            observed_during_open, 1,
            "download guard must be registered before download_record and File::open"
        );
        assert_eq!(state.downloads().count(&channel_id), 0);
    }
}
