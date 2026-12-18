//! `GET /api/v1/page-app/changes` (PAG-9 S1-S4): the
//! owner's page-change scope streamed as `changed`
//! signals, with a heartbeat that re-checks the token.
//! TS `page-app-routes.ts` the changes route.

use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::HeaderMap;
use axum::response::Response;
use futures_util::StreamExt;
use tokio::sync::mpsc;

use rakazo_db::pages::apps::app_version_value;
use rakazo_db::space_changes::pages_scope;

use super::app_routes::{AppAccess, still_authorized, with_app};
use super::PagesPgState;
use crate::client_ip::ClientIp;

/// `GET /api/v1/page-app/changes`: read the value first,
/// signal at once, then signal only on real changes; the
/// heartbeat ends the stream when the token dies, and a
/// broken subscription ends it so the app reconnects.
pub(crate) async fn changes_h(
    State(state): State<PagesPgState>,
    headers: HeaderMap,
    ip: Option<Extension<ClientIp>>,
) -> Response {
    let inner = state.clone();
    with_app(&state, &headers, ip.map(|Extension(ip)| ip), |access| async move {
        Ok(stream_response(&inner, access))
    })
    .await
}

fn stream_response(state: &PagesPgState, access: AppAccess) -> Response {
    let (sender, receiver) = mpsc::channel::<Result<String, std::io::Error>>(16);
    let probe_state = state.clone();
    let pool = state.pool.clone();
    let heartbeat = state.heartbeat;
    let authorization = access.authorization.clone();
    let app_id = access.app_id.clone();
    let page_id = access.page_id.clone();
    let user_id = access.user_id.clone();
    tokio::spawn(async move {
        let Ok(mut seen) = app_version_value(&pool, &page_id, &user_id).await else {
            return;
        };
        if sender.send(Ok("data: changed\n\n".to_string())).await.is_err() {
            return;
        }
        let mut listener = match sqlx::postgres::PgListener::connect_with(&pool).await {
            Ok(listener) => listener,
            Err(_) => return,
        };
        if listener.listen("rakazo_events").await.is_err() {
            return;
        }
        let topic = format!("space-changes:{}", pages_scope(&user_id));
        let mut tick = tokio::time::interval(heartbeat);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // The first tick is immediate; the stream opens
        // with its signal above, so skip one beat.
        tick.tick().await;
        loop {
            tokio::select! {
                notice = listener.recv() => {
                    let Ok(notice) = notice else { return };
                    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(notice.payload()) else {
                        continue;
                    };
                    let matches = parsed.get("topic").and_then(serde_json::Value::as_str) == Some(topic.as_str())
                        && parsed.get("payload").and_then(serde_json::Value::as_str) == Some("pages");
                    if !matches {
                        continue;
                    }
                    let now = match app_version_value(&pool, &page_id, &user_id).await {
                        Ok(value) => value,
                        Err(_) => return,
                    };
                    if now == seen {
                        continue;
                    }
                    seen = now;
                    if sender.send(Ok("data: changed\n\n".to_string())).await.is_err() {
                        return;
                    }
                }
                _ = tick.tick() => {
                    if !still_authorized(&probe_state, &authorization, &app_id).await {
                        return;
                    }
                    if sender.send(Ok(": heartbeat\n\n".to_string())).await.is_err() {
                        return;
                    }
                }
            }
        }
    });
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|item| (item, receiver))
    });
    let mut response =
        axum::response::IntoResponse::into_response(Body::from_stream(stream.map(|item| item)));
    response.headers_mut().insert(
        "content-type",
        axum::http::HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    response.headers_mut().insert(
        "connection",
        axum::http::HeaderValue::from_static("keep-alive"),
    );
    response
}
