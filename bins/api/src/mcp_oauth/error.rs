//! OAuth error responses (CON-29 E1): `{"error": code}` plus
//! `error_description` when there is text, and the sign-in layer's
//! own 503 form when the database is out of reach.

use axum::{
    Json,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::auth_routes::AuthError;

/// One OAuth failure: status, wire error code, optional description,
/// extra headers. A database outage delegates to the sign-in layer's
/// unavailable error (503 with retry-after), as the other sign-in
/// routes answer.
#[derive(Debug)]
pub struct OAuthFailure {
    pub status: u16,
    pub error: &'static str,
    pub description: Option<String>,
    pub headers: HeaderMap,
    delegate: Option<Box<AuthError>>,
}

#[derive(Serialize)]
struct OAuthErrorBody<'a> {
    error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_description: Option<&'a str>,
}

impl OAuthFailure {
    pub fn new(status: u16, error: &'static str, description: Option<String>) -> Self {
        Self {
            status,
            error,
            description,
            headers: HeaderMap::new(),
            delegate: None,
        }
    }

    pub fn bad_request(error: &'static str, description: impl Into<String>) -> Self {
        Self::new(400, error, Some(description.into()))
    }

    pub fn invalid_client(description: impl Into<String>) -> Self {
        Self::bad_request("invalid_client", description)
    }

    /// The database is out of reach: the sign-in layer's 503 (which
    /// carries its own retry-after header).
    pub fn database_unavailable() -> Self {
        Self {
            status: 503,
            error: "server_error",
            description: None,
            headers: HeaderMap::new(),
            delegate: Some(Box::new(AuthError::unavailable())),
        }
    }

    /// `cache-control: no-store` + `pragma: no-cache` (the registration
    /// endpoint's no-store metadata, on success and errors alike).
    pub fn no_store(mut self) -> Self {
        self.headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
        self.headers
            .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        self
    }

    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.insert(name, value);
        self
    }
}

pub type HeaderName = axum::http::HeaderName;

impl From<rakazo_db::error::DbError> for OAuthFailure {
    fn from(_error: rakazo_db::error::DbError) -> Self {
        Self::database_unavailable()
    }
}

impl IntoResponse for OAuthFailure {
    fn into_response(self) -> Response {
        if let Some(delegate) = self.delegate {
            return delegate.into_response();
        }
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = OAuthErrorBody {
            error: self.error,
            error_description: self.description.as_deref(),
        };
        let mut response = (status, Json(body)).into_response();
        response.headers_mut().extend(self.headers);
        response
    }
}

/// The feature-off 404 (K0): the sign-in mount's blocked-path body.
pub fn feature_off_response() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "error": "Not available in version 1" })),
    )
        .into_response()
}
