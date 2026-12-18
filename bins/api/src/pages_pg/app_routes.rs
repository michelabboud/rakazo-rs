//! The installed-app HTTP routes (PAG-9): one bearer
//! token guard (`with_app`) in front of the view, picture,
//! saved-values, abilities, and self-delete routes under
//! `/api/v1/page-app`. TS
//! `apps/api/src/content/page-app-routes.ts` (the ask and
//! source routes are PAG-10/PAG-11).

use std::collections::HashMap;
use std::future::Future;

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post, put};
use axum::Router;
use base64::Engine;
use chrono::Utc;
use rakazo_contracts::artifacts::{
    PageAbility, PageAppView, PageImageSource,
};
use rakazo_contracts::ids::{Actor, Id};
use rakazo_db::pages::apps::{
    AppAccess as DbAppAccess, app_from_token, page_image_for_version, revoke_app,
    set_app_abilities,
};
use rakazo_db::pages::state::{SaveRefusal, save_reader_state, values_within_schema};
use serde_json::{Map, Value, json};
use sqlx::Row;

use super::PagesPgState;
use super::ask::{ask_events, ask_text, authorized_from};
use super::listing::detail_dto;
use crate::client_ip::ClientIp;
use crate::window_counter::throttle_key;

const REQUESTS_PER_APP_PER_MINUTE: u32 = 600;
const REQUESTS_PER_IP_PER_MINUTE: u32 = 1_200;
const SMALL_BODY_BYTES: usize = 4 * 1024;
const PAGE_STATE_MAX_BYTES_ROUTE: usize = 64 * 1024;

/// Who a valid token acts as: the app's owner in the app's
/// space, on the app's page — no page id is ever read from
/// the request (TS `PageAppAccess`).
#[derive(Clone)]
pub(crate) struct AppAccess {
    pub app_id: String,
    pub page_id: String,
    pub user_id: String,
    pub email: String,
    pub space_id: String,
    pub abilities: Vec<PageAbility>,
    /// The raw authorization header, for re-checks.
    pub authorization: String,
}

impl AppAccess {
    fn actor(&self) -> Actor {
        Actor {
            user_id: Id::new(self.user_id.clone()).expect("stored user id is an Id"),
            space_id: Id::new(self.space_id.clone()).expect("stored space id is an Id"),
            email: self.email.clone(),
            is_deployment_owner: false,
        }
    }
}

fn ability_from_word(word: &str) -> Option<PageAbility> {
    match word {
        "ask" => Some(PageAbility::Ask),
        "notify" => Some(PageAbility::Notify),
        _ => None,
    }
}

/// How a handler's work stopped, in the routes' own terms.
pub(crate) enum AppError {
    /// Another owner's (or a missing) record (TS
    /// `IsolationError`).
    NotFound,
    /// A known refusal with its code (TS `ClientError`).
    Client { status: u16, error: String, code: String },
    /// Anything else (TS rethrow; Hono answers 500).
    Internal,
}

type AppResult<T> = Result<T, AppError>;

fn headers(response: &mut Response) {
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        "referrer-policy",
        axum::http::HeaderValue::from_static("no-referrer"),
    );
}

fn app_json(status: StatusCode, value: Value) -> Response {
    let mut response = (status, Json(value)).into_response();
    headers(&mut response);
    response
}

fn error_json(status: StatusCode, error: &str) -> Response {
    app_json(status, json!({ "error": error }))
}

/// The bearer token inside the exact `Bearer <token>`
/// header form (TS `/^Bearer (\S+)$/`).
fn bearer_token(authorization: &str) -> Option<&str> {
    let token = authorization.strip_prefix("Bearer ")?;
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return None;
    }
    Some(token)
}

/// Whether the token still opens the same app (TS the
/// routes' `stillAuthorized`).
pub(crate) async fn still_authorized(state: &PagesPgState, authorization: &str, app_id: &str) -> bool {
    let Some(token) = bearer_token(authorization) else {
        return false;
    };
    match app_from_token(&state.pool, token, Utc::now().naive_utc()).await {
        Ok(Some(access)) => access.app_id == app_id,
        _ => false,
    }
}

fn to_access(access: DbAppAccess, authorization: String) -> AppAccess {
    AppAccess {
        app_id: access.app_id,
        page_id: access.page_id,
        user_id: access.user_id,
        email: access.email,
        space_id: access.space_id,
        abilities: access
            .abilities
            .iter()
            .filter_map(|word| ability_from_word(word))
            .collect(),
        authorization,
    }
}

/// The shared guard, in order: address limit, token, app
/// limit, space pause, then the handler (TS `withApp`).
pub(crate) async fn with_app<F, Fut>(
    state: &PagesPgState,
    http_headers: &HeaderMap,
    ip: Option<ClientIp>,
    handle: F,
) -> Response
where
    F: FnOnce(AppAccess) -> Fut,
    Fut: Future<Output = AppResult<Response>>,
{
    if state.addr_requests.count(&throttle_key(ip.and_then(|ip| ip.0))) > REQUESTS_PER_IP_PER_MINUTE
    {
        let mut response = error_json(StatusCode::TOO_MANY_REQUESTS, "Too many requests");
        response
            .headers_mut()
            .insert("retry-after", axum::http::HeaderValue::from_static("60"));
        return response;
    }
    let authorization = http_headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let token = bearer_token(&authorization).map(str::to_owned);
    let access = match token {
        Some(token) => match app_from_token(&state.pool, &token, Utc::now().naive_utc()).await {
            Ok(Some(access)) => to_access(access, authorization),
            _ => return error_json(StatusCode::UNAUTHORIZED, "Unauthorized"),
        },
        None => return error_json(StatusCode::UNAUTHORIZED, "Unauthorized"),
    };
    if state.app_requests.count(&access.app_id) > REQUESTS_PER_APP_PER_MINUTE {
        let mut response = error_json(StatusCode::TOO_MANY_REQUESTS, "Too many requests");
        response
            .headers_mut()
            .insert("retry-after", axum::http::HeaderValue::from_static("60"));
        return response;
    }
    let paused = sqlx::query("SELECT \"pausedAt\" FROM spaces WHERE id = $1")
        .bind(&access.space_id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
        .and_then(|row| row.try_get::<Option<chrono::NaiveDateTime>, _>("pausedAt").ok())
        .flatten()
        .is_some();
    if paused {
        return app_json(
            StatusCode::FORBIDDEN,
            json!({ "error": "This space is paused", "code": "SPACE_PAUSED" }),
        );
    }
    match handle(access).await {
        Ok(mut response) => {
            headers(&mut response);
            response
        }
        Err(AppError::NotFound) => error_json(StatusCode::NOT_FOUND, "Not found"),
        Err(AppError::Client { status, error, code }) => app_json(
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            json!({ "error": error, "code": code }),
        ),
        Err(AppError::Internal) => error_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
    }
}

/// Read a bounded JSON body (TS `jsonBody`): over the cap
/// or unparseable reads as no body.
fn json_body(body: &Bytes, max_bytes: usize) -> Option<Value> {
    if body.len() > max_bytes {
        return None;
    }
    serde_json::from_slice(body).ok()
}

/// One key exactly, named `key` (TS strict body schemas).
fn only_key<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    if object.len() == 1 {
        object.get(key)
    } else {
        None
    }
}

/// `GET /api/v1/page-app` (TS the view route): the app id,
/// the owner's page detail, and the approved abilities.
pub(crate) async fn view_h(
    State(state): State<PagesPgState>,
    headers: HeaderMap,
    ip: Option<Extension<ClientIp>>,
) -> Response {
    let inner = state.clone();
    with_app(&state, &headers, ip.map(|Extension(ip)| ip), |access| async move {
        let actor = access.actor();
        let page = detail_dto(&inner, &actor, &access.page_id, None, false)
            .await
            .map_err(|err| {
                if err.status == 404 {
                    AppError::NotFound
                } else {
                    AppError::Internal
                }
            })?;
        let app_id = Id::new(access.app_id.clone()).map_err(|_| AppError::Internal)?;
        Ok(app_json(
            StatusCode::OK,
            serde_json::to_value(PageAppView {
                app_id,
                page,
                approved: access.abilities.clone(),
            })
            .expect("contracts value serializes"),
        ))
    })
    .await
}

/// `GET /api/v1/page-app/images/{imageId}` (TS the picture
/// route): the stored picture as a data URL.
pub(crate) async fn image_h(
    State(state): State<PagesPgState>,
    headers: HeaderMap,
    ip: Option<Extension<ClientIp>>,
    Path(image_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let inner = state.clone();
    with_app(&state, &headers, ip.map(|Extension(ip)| ip), |access| async move {
        let requested = query
            .get("version")
            .and_then(|raw| raw.parse::<i64>().ok())
            .filter(|version| *version > 0);
        let version = match requested.and_then(|value| i32::try_from(value).ok()) {
            Some(version) => version,
            None => {
                let summary = rakazo_db::pages::require_page(
                    &inner.pool,
                    &access.space_id,
                    &access.user_id,
                    &access.page_id,
                )
                .await
                .map_err(|_| AppError::Internal)?
                .ok_or(AppError::NotFound)?;
                summary.current_version
            }
        };
        let image = page_image_for_version(
            &inner.pool,
            &access.space_id,
            &access.user_id,
            &access.page_id,
            version,
            &image_id,
        )
        .await
        .map_err(|_| AppError::Internal)?
        .ok_or(AppError::NotFound)?;
        let bytes = inner
            .artifacts
            .read_bytes(
                &inner.pool,
                inner.keyring.as_deref(),
                &image.space_id,
                &image.storage_key,
            )
            .await
            .map_err(|_| AppError::Internal)?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        Ok(app_json(
            StatusCode::OK,
            serde_json::to_value(PageImageSource {
                src: format!("data:{};base64,{encoded}", image.mime_type),
            })
            .expect("contracts value serializes"),
        ))
    })
    .await
}

/// `PUT /api/v1/page-app/state` (TS the saved-values
/// route): a strict `{values}` body within the schema.
pub(crate) async fn state_h(
    State(state): State<PagesPgState>,
    headers: HeaderMap,
    ip: Option<Extension<ClientIp>>,
    body: Bytes,
) -> Response {
    let inner = state.clone();
    with_app(&state, &headers, ip.map(|Extension(ip)| ip), |access| async move {
        let parsed = json_body(&body, PAGE_STATE_MAX_BYTES_ROUTE + SMALL_BODY_BYTES)
            .and_then(|value| value.as_object().cloned());
        let values = parsed
            .as_ref()
            .and_then(|object| only_key(object, "values"))
            .and_then(Value::as_object)
            .filter(|values| values_within_schema(values));
        let Some(values) = values else {
            return Ok(error_json(StatusCode::BAD_REQUEST, "Invalid values"));
        };
        match save_reader_state(
            &inner.pool,
            &access.space_id,
            &access.page_id,
            &access.user_id,
            values,
        )
        .await
        {
            Ok(Ok(())) => Ok(app_json(StatusCode::OK, json!({ "ok": true }))),
            Ok(Err(SaveRefusal::Limit(message))) => Err(AppError::Client {
                status: 400,
                error: message.to_owned(),
                code: "PAGE_STATE_LIMIT".to_owned(),
            }),
            Ok(Err(SaveRefusal::PageGone)) => Err(AppError::NotFound),
            Err(_) => Err(AppError::Internal),
        }
    })
    .await
}

/// The asked abilities from a strict `{abilities}` body:
/// at most two, known, unrepeated (plan N1).
fn asked_abilities(body: &Value) -> Option<Vec<String>> {
    let object = body.as_object()?;
    let Value::Array(items) = only_key(object, "abilities")? else {
        return None;
    };
    if items.len() > 2 {
        return None;
    }
    let mut asked: Vec<String> = Vec::new();
    for item in items {
        let word = item.as_str()?;
        if ability_from_word(word).is_none() || asked.iter().any(|seen| seen == word) {
            return None;
        }
        asked.push(word.to_owned());
    }
    Some(asked)
}

/// `PUT /api/v1/page-app/abilities` (TS the abilities
/// route): re-approve against the current version.
pub(crate) async fn abilities_h(
    State(state): State<PagesPgState>,
    headers: HeaderMap,
    ip: Option<Extension<ClientIp>>,
    body: Bytes,
) -> Response {
    let inner = state.clone();
    with_app(&state, &headers, ip.map(|Extension(ip)| ip), |access| async move {
        let asked = json_body(&body, SMALL_BODY_BYTES).and_then(|value| asked_abilities(&value));
        let Some(asked) = asked else {
            return Ok(error_json(StatusCode::BAD_REQUEST, "Invalid abilities"));
        };
        match set_app_abilities(&inner.pool, &access.app_id, &asked).await {
            Ok(Some(approved)) => Ok(app_json(
                StatusCode::OK,
                json!({
                    "approved": approved
                        .iter()
                        .filter_map(|word| ability_from_word(word))
                        .collect::<Vec<_>>(),
                }),
            )),
            Ok(None) => Err(AppError::Client {
                status: 404,
                error: "Not Found".to_owned(),
                code: "NOT_FOUND".to_owned(),
            }),
            Err(_) => Err(AppError::Internal),
        }
    })
    .await
}

/// `DELETE /api/v1/page-app` (TS the self-delete route).
pub(crate) async fn delete_h(
    State(state): State<PagesPgState>,
    headers: HeaderMap,
    ip: Option<Extension<ClientIp>>,
) -> Response {
    let inner = state.clone();
    with_app(&state, &headers, ip.map(|Extension(ip)| ip), |access| async move {
        revoke_app(&inner.pool, &access.app_id)
            .await
            .map_err(|_| AppError::Internal)?;
        Ok(app_json(StatusCode::OK, json!({ "ok": true })))
    })
    .await
}

/// `POST /api/v1/page-app/ask` (TS the ask route, PAG-10
/// R1-R4): the first event is waited for before the
/// response starts, so setup refusals stay HTTP errors.
pub(crate) async fn ask_h(
    State(state): State<PagesPgState>,
    headers: HeaderMap,
    ip: Option<Extension<ClientIp>>,
    body: Bytes,
) -> Response {
    let inner = state.clone();
    with_app(&state, &headers, ip.map(|Extension(ip)| ip), |access| async move {
        let parsed = json_body(&body, 16 * 1024)
            .and_then(|value| value.as_object().cloned());
        let fields = parsed.as_ref().and_then(|object| {
            if object.len() == 2 {
                Some((
                    object.get("text")?.as_str()?,
                    object.get("clientNonce")?.as_str()?,
                ))
            } else {
                None
            }
        });
        let Some((raw_text, nonce)) = fields else {
            return Ok(error_json(StatusCode::BAD_REQUEST, "Invalid question"));
        };
        let Some(text) = ask_text(raw_text, nonce) else {
            return Ok(error_json(StatusCode::BAD_REQUEST, "Invalid question"));
        };
        if !access.abilities.contains(&PageAbility::Ask) {
            return Ok(error_json(
                StatusCode::FORBIDDEN,
                "Asking is not allowed for this app",
            ));
        }
        let probe_state = inner.clone();
        let authorization = access.authorization.clone();
        let app_id = access.app_id.clone();
        let authorized = authorized_from(move || {
            let probe_state = probe_state.clone();
            let authorization = authorization.clone();
            let app_id = app_id.clone();
            async move { still_authorized(&probe_state, &authorization, &app_id).await }
        });
        let actor = access.actor();
        let mut receiver = ask_events(&inner, &actor, &access.page_id, &text, nonce, authorized)
            .await
            .map_err(|refusal| refusal.into_app())?;
        let first = match receiver.recv().await {
            Some(Ok(event)) => event,
            _ => return Err(AppError::Internal),
        };

        let stream = futures_util::stream::unfold(
            (receiver, Some(first)),
            |(mut receiver, first)| async move {
                if let Some(event) = first {
                    let text = format!("{}\n", serde_json::to_string(&event).expect("event serializes"));
                    return Some((Ok::<String, std::io::Error>(text), (receiver, None)));
                }
                match receiver.recv().await {
                    Some(Ok(event)) => {
                        let text = format!("{}\n", serde_json::to_string(&event).expect("event serializes"));
                        Some((Ok::<String, std::io::Error>(text), (receiver, None)))
                    }
                    _ => None,
                }
            },
        );
        let mut response = axum::body::Body::from_stream(stream).into_response();
        response.headers_mut().insert(
            "content-type",
            axum::http::HeaderValue::from_static("application/x-ndjson; charset=utf-8"),
        );
        Ok(response)
    })
    .await
}

/// The app routes under their one mount (TS
/// `mountPageAppRoutes` minus ask/source, which are
/// PAG-10/PAG-11).
pub fn router(state: PagesPgState) -> Router {
    Router::new()
        .route("/api/v1/page-app", get(view_h).delete(delete_h))
        .route("/api/v1/page-app/images/{imageId}", get(image_h))
        .route("/api/v1/page-app/state", put(state_h))
        .route("/api/v1/page-app/abilities", put(abilities_h))
        .route("/api/v1/page-app/changes", get(super::app_changes::changes_h))
        .route("/api/v1/page-app/ask", post(ask_h))
        .with_state(state)
}
