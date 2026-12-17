//! App association files (ACC-20 F1-F2): which native apps can
//! use this server's passkeys. Each file exists only when the
//! deployment names its apps. TS source:
//! `apps/api/src/http/app-association.ts`, env parsing in
//! `apps/api/src/env.ts`.

use std::sync::Arc;

use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;

/// Package of the Rakazo Android app (apps/mobile/app.json).
const ANDROID_PACKAGE: &str = "com.rakazo.app";

/// The configured passkey app identities.
#[derive(Debug, Clone, Default)]
pub struct AppAssociation {
    pub apple_app_ids: Vec<String>,
    pub android_cert_fingerprints: Vec<String>,
}

fn list(value: Option<String>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// SHA-256 signing certificate fingerprints, normalized to the
/// `AA:BB:…` form Digital Asset Links uses. A value that is no
/// SHA-256 fingerprint stops the start (F2).
fn android_cert_fingerprints(value: Option<String>) -> Vec<String> {
    list(value)
        .iter()
        .map(|fingerprint| {
            let hex: String = fingerprint.chars().filter(|c| *c != ':').collect();
            if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                panic!("PASSKEY_ANDROID_CERT_SHA256 must list SHA-256 fingerprints");
            }
            let upper = hex.to_ascii_uppercase();
            (0..64)
                .step_by(2)
                .map(|at| &upper[at..at + 2])
                .collect::<Vec<_>>()
                .join(":")
        })
        .collect()
}

impl AppAssociation {
    /// Parse the passkey env lists (TS `env.ts`).
    pub fn from_env() -> Self {
        Self {
            apple_app_ids: list(std::env::var("PASSKEY_APPLE_APP_IDS").ok()),
            android_cert_fingerprints: android_cert_fingerprints(
                std::env::var("PASSKEY_ANDROID_CERT_SHA256").ok(),
            ),
        }
    }
}

async fn apple(Extension(state): Extension<Arc<AppAssociation>>) -> Response {
    if state.apple_app_ids.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    axum::Json(json!({ "webcredentials": { "apps": state.apple_app_ids } })).into_response()
}

async fn android(Extension(state): Extension<Arc<AppAssociation>>) -> Response {
    if state.android_cert_fingerprints.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    axum::Json(json!([{
        "relation": ["delegate_permission/common.get_login_creds"],
        "target": {
            "namespace": "android_app",
            "package_name": ANDROID_PACKAGE,
            "sha256_cert_fingerprints": state.android_cert_fingerprints,
        },
    }]))
    .into_response()
}

/// The two association files over the configured identities.
pub fn router(state: AppAssociation) -> Router {
    Router::new()
        .route("/.well-known/apple-app-site-association", get(apple))
        .route("/.well-known/assetlinks.json", get(android))
        .layer(Extension(Arc::new(state)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_lists_split_on_commas_and_space() {
        assert_eq!(
            list(Some("a.com, b.com  c.com".to_string())),
            ["a.com", "b.com", "c.com"]
        );
        assert!(list(None).is_empty());
        assert!(list(Some(" , ".to_string())).is_empty());
    }

    #[test]
    fn fingerprints_normalize_to_colon_pairs() {
        let lower = "aabbccdd".repeat(8);
        let expected = vec![(0..8).map(|_| "AA:BB:CC:DD").collect::<Vec<_>>().join(":")];
        assert_eq!(android_cert_fingerprints(Some(lower.clone())), expected);
        let coloned = format!("{}:{}", &lower[..32], &lower[32..]);
        assert_eq!(android_cert_fingerprints(Some(coloned)), expected);
    }

    #[test]
    #[should_panic(expected = "PASSKEY_ANDROID_CERT_SHA256 must list SHA-256 fingerprints")]
    fn bad_fingerprints_stop_the_start() {
        android_cert_fingerprints(Some("xyz".to_string()));
    }
}
