//! Attachment bytes as raw HTTP bodies (PAG-4): a large file
//! streams to and from storage instead of sitting in memory as
//! base64 JSON. Each route authorizes the same way as
//! `artifacts.create` and `artifacts.get`, behind the cross-site
//! cookie guard. TS source:
//! `apps/api/src/content/artifact-routes.ts`.

use std::{
    collections::HashMap,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::Stream;
use http_body::{Body as _, Frame};
use http_body_util::BodyExt;
use rakazo_contracts::{
    ids::Id,
    spaces::SpaceChangeKind,
    threads_attachments::{ARTIFACT_NAME_MAX_LENGTH, attachment_size_label},
};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use crate::{
    artifact_storage::ArtifactReader,
    artifacts_pg::PgArtifactsStore,
    auth_guard::{ActorContext, TrustedOrigins},
    rpc::RpcError,
    rpc_artifacts2::sid,
};

#[derive(Clone)]
struct RouteState {
    store: Arc<PgArtifactsStore>,
    origins: TrustedOrigins,
}

/// The upload and download routes over one artifacts store. The
/// general router body limit is disabled here: the upload route
/// enforces its own limit (M6) so an over-limit length answers
/// 413 before the body is read and a streaming overflow 400.
pub(crate) fn router_with_store(store: Arc<PgArtifactsStore>, origins: TrustedOrigins) -> Router {
    Router::new()
        .route("/api/artifacts", post(upload))
        .route("/api/artifacts/{artifactId}", get(download))
        .with_state(RouteState { store, origins })
        .layer(DefaultBodyLimit::disable())
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

/// TS `failure`: not-found reads 404, validation 400, other client
/// errors keep their status and text, anything else is a 500
/// naming the failed transfer.
fn failure(err: RpcError, action: &str) -> Response {
    if err.code == "NOT_FOUND" {
        return json_error(StatusCode::NOT_FOUND, "Not found");
    }
    if err.status < 500 {
        let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_REQUEST);
        return json_error(status, &err.message);
    }
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        &format!("Attachment {action} failed."),
    )
}

fn cookie_authenticated(headers: &HeaderMap) -> bool {
    headers.contains_key(header::COOKIE)
}

/// TS `crossSiteCookieRequest`: a cookie request whose Origin is
/// present and untrusted.
fn cross_site_cookie_request(headers: &HeaderMap, origins: &TrustedOrigins) -> bool {
    cookie_authenticated(headers)
        && headers.contains_key(header::ORIGIN)
        && origins.refuses_origin(headers)
}

/// TS `crossSiteCookieGet`: the request guard, plus Fetch Metadata
/// saying another site started the request with no Origin at all.
fn cross_site_cookie_get(headers: &HeaderMap, origins: &TrustedOrigins) -> bool {
    if cross_site_cookie_request(headers, origins) {
        return true;
    }
    if !cookie_authenticated(headers) {
        return false;
    }
    let site = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    (site == "cross-site" || site == "same-site") && !headers.contains_key(header::ORIGIN)
}

/// The file's name rides URI-encoded in a header, so it stays out
/// of URL access logs; a malformed encoding reads as no name.
fn file_name_header(headers: &HeaderMap) -> String {
    match headers
        .get("x-rakazo-file-name")
        .and_then(|value| value.to_str().ok())
    {
        Some(value) => percent_decode(value),
        None => String::new(),
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = |at: usize| -> Option<u8> {
                let pair = value.get(at..at + 2)?;
                u8::from_str_radix(pair, 16).ok()
            };
            match hex(i + 1) {
                Some(byte) => {
                    out.push(byte);
                    i += 3;
                }
                None => return String::new(),
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

/// TS `readTarget`: the bot or group a request names; None when it
/// names neither, both, or a NUL byte anywhere (Postgres refuses
/// NUL in text, which would surface as a server error).
fn read_target(
    query: &HashMap<String, String>,
    artifact_id: Option<&str>,
) -> Option<(Option<Id>, Option<Id>)> {
    let nul_free = query.values().all(|value| !value.contains('\0'))
        && artifact_id.is_none_or(|id| !id.contains('\0'));
    if !nul_free {
        return None;
    }
    let bot_id = query.get("botId").filter(|value| !value.is_empty());
    let group_id = query.get("groupId").filter(|value| !value.is_empty());
    if bot_id.is_some() == group_id.is_some() {
        return None;
    }
    Some((
        bot_id.map(|value| sid(value)),
        group_id.map(|value| sid(value)),
    ))
}

/// TS `.length` counts UTF-16 units.
fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Request body as an `AsyncRead` storage can stream from.
struct BodyReader {
    stream: Pin<Box<dyn Stream<Item = Result<Frame<Bytes>, axum::Error>> + Send>>,
    leftover: Option<Bytes>,
}

impl BodyReader {
    fn new(body: Body) -> Self {
        Self {
            stream: Box::pin(body.into_stream()),
            leftover: None,
        }
    }
}

impl AsyncRead for BodyReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if let Some(data) = &self.leftover {
                let n = data.len().min(buf.remaining());
                if n == 0 {
                    return Poll::Ready(Ok(()));
                }
                buf.put_slice(&data[..n]);
                self.leftover = if n == data.len() {
                    None
                } else {
                    Some(data.slice(n..))
                };
                return Poll::Ready(Ok(()));
            }
            match self.stream.as_mut().poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(Err(err))) => {
                    return Poll::Ready(Err(io::Error::other(err.to_string())));
                }
                Poll::Ready(Some(Ok(frame))) => {
                    if let Some(data) = frame.data_ref()
                        && !data.is_empty()
                    {
                        self.leftover = Some(data.clone());
                    }
                }
            }
        }
    }
}

async fn upload(
    State(state): State<RouteState>,
    headers: HeaderMap,
    actor: Option<Extension<ActorContext>>,
    Query(query): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    if cross_site_cookie_request(&headers, &state.origins) {
        return json_error(StatusCode::FORBIDDEN, "Request origin is not allowed.");
    }
    let Some(Extension(actor)) = actor else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let target = read_target(&query, None);
    let name = file_name_header(&headers);
    let name = name.trim().to_owned();
    let mime_type = query
        .get("mimeType")
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();
    let client_nonce = query
        .get("clientNonce")
        .filter(|value| !value.is_empty())
        .cloned();
    let expected_thread_id = query
        .get("expectedThreadId")
        .filter(|value| !value.is_empty())
        .cloned();
    // A non-simple content type also keeps a cross-site form post
    // from uploading.
    let content_type_ok = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        == Some("application/octet-stream");
    if !content_type_ok
        || body.is_end_stream()
        || target.is_none()
        || name.is_empty()
        || name.contains('\0')
        || utf16_len(&name) > ARTIFACT_NAME_MAX_LENGTH
        || mime_type.is_empty()
        || client_nonce
            .as_deref()
            .is_some_and(|nonce| utf16_len(nonce) > 200)
    {
        return json_error(StatusCode::BAD_REQUEST, "Invalid attachment upload.");
    }
    let (bot_id, group_id) = target.expect("target checked above");
    let max_bytes = state.store.upload_limit();
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if declared > max_bytes {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!(
                "Attachment exceeds the {} limit",
                attachment_size_label(max_bytes)
            ),
        );
    }
    let expected_thread = expected_thread_id.as_deref().map(sid);
    let mut reader = BodyReader::new(body);
    let created = state
        .store
        .create_stream(
            &actor,
            bot_id.as_ref(),
            group_id.as_ref(),
            expected_thread.as_ref(),
            &name,
            &mime_type,
            client_nonce.as_deref(),
            &mut reader,
        )
        .await;
    match created {
        Ok(artifact) => {
            rakazo_db::space_changes::publish(
                state.store.pool(),
                actor.actor.space_id.as_str(),
                SpaceChangeKind::Artifacts,
            )
            .await;
            let mut response =
                Json(serde_json::to_value(artifact).unwrap_or_default()).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(err) => failure(err, "upload"),
    }
}

struct DownloadState {
    reader: ArtifactReader,
    first: Option<Bytes>,
}

async fn download(
    State(state): State<RouteState>,
    headers: HeaderMap,
    actor: Option<Extension<ActorContext>>,
    Query(query): Query<HashMap<String, String>>,
    Path(artifact_id): Path<String>,
) -> Response {
    if cross_site_cookie_get(&headers, &state.origins) {
        return json_error(StatusCode::FORBIDDEN, "Request origin is not allowed.");
    }
    let Some(Extension(actor)) = actor else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let Some((bot_id, group_id)) = read_target(&query, Some(&artifact_id)) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid artifact request.");
    };
    let if_none_match = headers
        .get("if-none-match")
        .and_then(|value| value.to_str().ok());
    let opened = state
        .store
        .open_download(
            &actor,
            &sid(&artifact_id),
            bot_id.as_ref(),
            group_id.as_ref(),
            if_none_match,
        )
        .await;
    let download = match opened {
        Ok(download) => download,
        Err(err) => return failure(err, "download"),
    };
    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    response_headers.insert(
        header::VARY,
        HeaderValue::from_static("Cookie, Authorization"),
    );
    response_headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(etag) = HeaderValue::from_str(&download.etag) {
        response_headers.insert(header::ETAG, etag);
    }
    let Some(mut reader) = download.reader else {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        *response.headers_mut() = response_headers;
        return response;
    };
    // Storage reads after the handler returns, so the first chunk
    // is read now: a missing or undecryptable file answers with an
    // error status instead of a 200.
    let mut first = vec![0u8; 8192];
    match reader.read(&mut first).await {
        Ok(n) => first.truncate(n),
        Err(err) => {
            tracing::error!(error = %err, "artifact download failed");
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Attachment download failed.",
            );
        }
    }
    let stream = futures_util::stream::unfold(
        DownloadState {
            reader,
            first: Some(Bytes::from(first)),
        },
        |mut state| async move {
            if let Some(first) = state.first.take() {
                return if first.is_empty() {
                    read_next(state).await
                } else {
                    Some((Ok(first), state))
                };
            }
            read_next(state).await
        },
    );
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&download.artifact.mime_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    response_headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment"),
    );
    response_headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    let mut response = Response::new(Body::from_stream(stream));
    *response.headers_mut() = response_headers;
    response
}

async fn read_next(mut state: DownloadState) -> Option<(Result<Bytes, io::Error>, DownloadState)> {
    let mut buf = vec![0u8; 64 * 1024];
    match state.reader.read(&mut buf).await {
        Ok(0) => None,
        Ok(n) => {
            buf.truncate(n);
            Some((Ok(Bytes::from(buf)), state))
        }
        Err(err) => Some((Err(err), state)),
    }
}
