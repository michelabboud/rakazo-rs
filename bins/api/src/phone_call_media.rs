//! The provider's media socket route (MTG-17): frames are
//! media-sized, anything far larger is not the provider.
//! TS source: `phoneCallBridge.handleUpgrade` in
//! `phone-call-bridge.ts`, mounted beside the webhooks.

use std::sync::Arc;

use axum::extract::{State, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::Response;

use crate::phone_call_http::PhoneCallPgState;

/// A 64 KiB frame cap: media frames are 20 ms of audio.
pub const MAX_MEDIA_MESSAGE_BYTES: usize = 64 * 1024;

/// GET the media route: upgrade, then hand the socket to
/// the bridge.
pub async fn media_socket(
    State(state): State<PhoneCallPgState>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(bridge) = &state.bridge else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let bridge = Arc::clone(bridge);
    upgrade
        .max_message_size(MAX_MEDIA_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            bridge.accept(socket).await;
        })
        .into_response()
}

use axum::response::IntoResponse;
