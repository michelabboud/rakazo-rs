//! The API's side of phone calls (MTG-16/17): the shared
//! service state, the provider's webhooks (status callbacks
//! and calls to the deployment's numbers), and the media
//! socket, mounted outside the session guard — only the
//! signature counts. TS sources:
//! `apps/api/src/phone-calls/app-phone-calls.ts`,
//! `phone-call-routes.ts` (`mountPhoneCallWebhooks`).

use std::sync::Arc;

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::telephony::WebhookVerdict;
use rakazo_db::phone_call_service::{PHONE_LINE_INBOUND_MESSAGE, PhoneCallService};
use rakazo_db::queue::PgJobQueue;

/// The phone-call service for this process, shared by the
/// RPC handlers, the webhooks and (MTG-17) the bridge.
/// Absent without telephony configured.
#[derive(Clone)]
pub struct PhoneCallPgState {
    pub service: Option<Arc<PhoneCallService>>,
    /// The media bridge (MTG-17), built when telephony is
    /// configured; `current_bridge` reaches it for drain.
    pub bridge: Option<Arc<crate::phone_call_bridge::PhoneCallBridge>>,
}

impl PhoneCallPgState {
    /// Build from the process environment over `pool`: the
    /// deployment's service, with the bridge standing (the API
    /// process carries the audio). A configuration error is
    /// logged and reads as unconfigured here; the worker
    /// refuses its start on the same error.
    pub fn from_pool(pool: Option<PgPool>) -> Self {
        let Some(pool) = pool else {
            return Self {
                service: None,
                bridge: None,
            };
        };
        let ring = ContentKeyRing::from_process_env().map(Arc::new);
        let queue = Arc::new(PgJobQueue::new(pool.clone()));
        let env: std::collections::HashMap<String, String> = std::env::vars().collect();
        let service = match PhoneCallService::from_env(
            pool.clone(),
            ring,
            Arc::clone(&queue),
            &|name| env.get(name).cloned(),
            None,
        ) {
            Ok(Some(service)) => {
                service.set_bridge_ready(true);
                Some(Arc::new(service))
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(error = %error, "phone calls not configured");
                None
            }
        };
        let bridge = match &service {
            Some(service) => {
                let secrets =
                    rakazo_db::secrets::SecretStore::from_process_env().ok().map(Arc::new);
                let factory =
                    crate::phone_call_bridge::default_session_factory(pool.clone(), secrets);
                Some(crate::phone_call_bridge::PhoneCallBridge::new(
                    Arc::clone(service),
                    pool,
                    Arc::clone(&queue),
                    factory,
                ))
            }
            None => None,
        };
        Self { service, bridge }
    }

    /// State over a caller-built service (tests).
    pub fn with_service(service: Arc<PhoneCallService>) -> Self {
        Self {
            service: Some(service),
            bridge: None,
        }
    }

    /// State with a caller-built bridge (tests).
    pub fn with_bridge(
        service: Arc<PhoneCallService>,
        bridge: Arc<crate::phone_call_bridge::PhoneCallBridge>,
    ) -> Self {
        Self {
            service: Some(service),
            bridge: Some(bridge),
        }
    }
}

/// The provider's callbacks, or an empty router without
/// telephony. Bodies are capped at 64 KiB (413 past it);
/// the signature is checked over our own address, not the
/// one received (H25).
pub fn mounted(state: PhoneCallPgState) -> Router {
    if state.service.is_none() {
        return Router::new();
    }
    let mut router = Router::new()
        .route(
            rakazo_db::phone_call_service::STATUS_ROUTE,
            post(status_webhook),
        )
        .route(
            rakazo_db::phone_call_service::INBOUND_ROUTE,
            post(inbound_webhook),
        );
    if state.bridge.is_some() {
        router = router.route(
            rakazo_db::phone_call_service::MEDIA_ROUTE,
            axum::routing::get(crate::phone_call_media::media_socket),
        );
    }
    router
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
        .with_state(state)
}

fn signature_of(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-twilio-signature")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

async fn status_webhook(
    State(state): State<PhoneCallPgState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(service) = &state.service else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let raw = String::from_utf8_lossy(&body).into_owned();
    let verdict = service.telephony().verify_webhook(
        &service.status_url(),
        &raw,
        signature_of(&headers).as_deref(),
    );
    match verdict {
        WebhookVerdict::Invalid => StatusCode::UNAUTHORIZED.into_response(),
        WebhookVerdict::Ignored => StatusCode::NO_CONTENT.into_response(),
        WebhookVerdict::Observation(observation) => {
            match service.observe(&observation).await {
                Ok(()) => StatusCode::NO_CONTENT.into_response(),
                Err(error) => {
                    tracing::warn!(error = %error, "phone call status callback failed");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
    }
}

async fn inbound_webhook(
    State(state): State<PhoneCallPgState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(service) = &state.service else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let raw = String::from_utf8_lossy(&body).into_owned();
    let verdict = service.telephony().verify_webhook(
        &service.inbound_url(),
        &raw,
        signature_of(&headers).as_deref(),
    );
    if verdict == WebhookVerdict::Invalid {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (content_type, text) = service.telephony().inbound_response(PHONE_LINE_INBOUND_MESSAGE);
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, content_type)],
        text,
    )
        .into_response()
}
