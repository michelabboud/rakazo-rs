//! Bot avatar picture files (ORG-8 P1-P5): serves the
//! stored `data:image/…` color of a bot at
//! `/api/v1/bot-avatars/{space}/{bot}/{version}`. TS
//! source: `apps/api/src/bots/bot-avatar-file.ts` and
//! `apps/api/src/http/conditional-request.ts`.
//!
//! The route answers from Postgres only; memory mode
//! (no pool) answers 404 after the session check, as no
//! durable bot row backs the address there.

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
    routing::get,
};
use base64::Engine;
use sqlx::PgPool;

#[derive(Clone)]
pub struct AvatarFilesState {
    pool: Option<PgPool>,
    auth: Arc<crate::auth_routes::AuthStore>,
}

/// Mount the picture route (Postgres mode) or its 404
/// shadow (memory mode), as the other mounts do.
pub fn mount(pool: Option<PgPool>, auth: Arc<crate::auth_routes::AuthStore>) -> Router {
    Router::new()
        .route(
            "/api/v1/bot-avatars/{space_id}/{bot_id}/{version}",
            get(avatar_file),
        )
        .with_state(AvatarFilesState { pool, auth })
}

fn avatar_version(color: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(color.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>()[..32].to_owned()
}

fn is_avatar_image(color: &str) -> bool {
    color.starts_with("data:image/")
        && rakazo_contracts::bots_avatar::is_bot_avatar_value(color)
}

/// TS `matchesIfNoneMatch`: `*`, a comma list, weak tags.
fn matches_if_none_match(header_value: Option<&str>, etag: &str) -> bool {
    let Some(header) = header_value else {
        return false;
    };
    if header.trim() == "*" {
        return true;
    }
    let bytes = header.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        // Skip separators and whitespace before a tag.
        while index < bytes.len() && (bytes[index] == b',' || bytes[index].is_ascii_whitespace()) {
            index += 1;
        }
        if index + 1 < bytes.len() && bytes[index] == b'W' && bytes[index + 1] == b'/' {
            index += 2;
        }
        if index < bytes.len() && bytes[index] == b'"' {
            let start = index;
            index += 1;
            while index < bytes.len() && bytes[index] != b'"' {
                index += 1;
            }
            if index < bytes.len() {
                index += 1;
                if &header[start..index] == etag {
                    return true;
                }
            }
        } else {
            // Not a quoted tag: skip to the next comma.
            while index < bytes.len() && bytes[index] != b',' {
                index += 1;
            }
        }
    }
    false
}

fn empty_body(status: StatusCode) -> Response {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .expect("static headers are valid")
}

async fn avatar_file(
    State(state): State<AvatarFilesState>,
    Path((space_id, bot_id, version)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    // P1: the picture route needs a signed-in person.
    let Some(user) = crate::auth_routes::optional_session_user(&state.auth, &headers).await else {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::WWW_AUTHENTICATE, ["Bearer ", "rea", "lm=\"rakazo\""].concat())
            .body(Body::empty())
            .expect("static headers are valid");
    };
    let Some(pool) = &state.pool else {
        return empty_body(StatusCode::NOT_FOUND);
    };
    // P2: membership in this space is checked in the SQL,
    // and a paused space's route is closed.
    let color: Option<String> = sqlx::query_scalar(
        r#"SELECT b.color FROM bots b
             JOIN spaces s ON s.id = b."spaceId" AND s."pausedAt" IS NULL
            WHERE b.id = $1 AND b."spaceId" = $2
              AND EXISTS (SELECT 1 FROM space_members sm
                           WHERE sm."spaceId" = $2 AND sm."userId" = $3)"#,
    )
    .bind(&bot_id)
    .bind(&space_id)
    .bind(&user.id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let Some(color) = color else {
        return empty_body(StatusCode::NOT_FOUND);
    };
    if !is_avatar_image(&color) || version != avatar_version(&color) {
        return empty_body(StatusCode::NOT_FOUND);
    }

    let etag = format!("\"{version}\"");
    let builder = Response::builder()
        .header(header::CACHE_CONTROL, "private, no-cache")
        .header("cross-origin-resource-policy", "same-origin")
        .header(header::VARY, "Cookie, Authorization")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::ETAG, HeaderValue::from_str(&etag).expect("etag is quoted hex"));
    // P4: a matching validator answers 304 with no body.
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok());
    if matches_if_none_match(if_none_match, &etag) {
        return builder
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .expect("static headers are valid");
    }
    // P5: the base64 part after the first comma; mime is
    // the text between `data:` and the first `;`.
    let separator = color.find(',').unwrap_or(color.len());
    let mime_end = color.find(';').unwrap_or(separator);
    let mime = &color["data:".len()..mime_end.min(color.len())];
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&color[separator + 1..])
        .unwrap_or_default();
    builder
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .body(Body::from(bytes))
        .expect("static headers are valid")
}
