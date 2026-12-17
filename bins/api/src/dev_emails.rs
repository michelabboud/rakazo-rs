//! Development mail emulator listing (ACC-20 D1): the mails
//! the local emulator captured, mounted only when that
//! emulator is the mail provider and the server runs in
//! development. TS source: `apps/api/src/app.ts` (the
//! `/api/dev/emails` mount).

use std::sync::Arc;

use axum::Router;
use axum::extract::Extension;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rakazo_adapters::mailer::EmulatorEmail;

/// GET /api/dev/emails: the captured mails as JSON, no-store.
async fn list_emails(Extension(emulator): Extension<Arc<EmulatorEmail>>) -> Response {
    let mut response = axum::Json(emulator.sent()).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

/// The route as the app mounts it (D1): only in development
/// with the mail emulator enabled; an empty router otherwise.
pub fn mounted_from_env() -> Router {
    let development = std::env::var("NODE_ENV").is_ok_and(|value| value.trim() == "development");
    if !development {
        return Router::new();
    }
    match rakazo_adapters::mailer::email_emulator_from_env(|key| std::env::var(key).ok()) {
        Ok(Some(emulator)) => router(Arc::new(emulator)),
        _ => Router::new(),
    }
}

/// The dev-emails route over one emulator instance.
pub fn router(emulator: Arc<EmulatorEmail>) -> Router {
    Router::new()
        .route("/api/dev/emails", get(list_emails))
        .layer(Extension(emulator))
}
