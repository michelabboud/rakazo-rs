//! Discovery documents (CON-29 P1–P3): the authorization-server
//! document and the protected-resource document, served with the
//! library's metadata cache header.

use axum::{
    Router,
    extract::{OriginalUri, State},
    http::{HeaderValue, Method, header},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::{Map, Value};

use super::{McpOAuth, error::feature_off_response};

/// The signing algorithms private_key_jwt announces. ES512 is not
/// announced (the plan's open point: `ring` cannot verify P-521).
pub const PRIVATE_KEY_JWT_ALGORITHMS: [&str; 9] = [
    "RS256", "RS384", "RS512", "PS256", "PS384", "PS512", "ES256", "ES384", "EdDSA",
];

/// DPoP signing algorithms announced (no ES512, as above).
pub const DPOP_ALGORITHMS: [&str; 4] = ["EdDSA", "ES256", "PS256", "RS256"];

const METADATA_CACHE_CONTROL: &str =
    "public, max-age=15, stale-while-revalidate=15, stale-if-error=86400";

fn metadata_response(body: Value) -> Response {
    let mut response = axum::Json(body).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(METADATA_CACHE_CONTROL),
    );
    response
}

/// P1: `GET /.well-known/oauth-authorization-server`.
pub fn authorization_server_metadata(mcp: &McpOAuth) -> Value {
    let base = &mcp.base_url;
    let endpoint = |path: &str| format!("{base}{path}");
    let mut document = Map::new();
    let mut put = |name: &str, value: Value| {
        document.insert(name.to_string(), value);
    };
    // Discovery-source fields merge under the server document.
    put("client_id_metadata_document_supported", Value::Bool(true));
    put("scopes_supported", serde_json::json!(["mcp:use", "offline_access"]));
    put("issuer", Value::String(mcp.config.issuer.clone()));
    put("authorization_endpoint", Value::String(endpoint("/oauth2/authorize")));
    put("token_endpoint", Value::String(endpoint("/oauth2/token")));
    put("jwks_uri", Value::String(endpoint("/jwks")));
    put("registration_endpoint", Value::String(endpoint("/oauth2/register")));
    put("introspection_endpoint", Value::String(endpoint("/oauth2/introspect")));
    put("revocation_endpoint", Value::String(endpoint("/oauth2/revoke")));
    put("response_types_supported", serde_json::json!(["code"]));
    put("response_modes_supported", serde_json::json!(["query"]));
    put(
        "grant_types_supported",
        serde_json::json!(["authorization_code", "refresh_token"]),
    );
    put(
        "token_endpoint_auth_methods_supported",
        serde_json::json!(["none", "client_secret_basic", "client_secret_post", "private_key_jwt"]),
    );
    put(
        "token_endpoint_auth_signing_alg_values_supported",
        Value::Array(
            PRIVATE_KEY_JWT_ALGORITHMS
                .iter()
                .map(|alg| Value::String((*alg).to_string()))
                .collect(),
        ),
    );
    let confidential: &[&str] = &["client_secret_basic", "client_secret_post", "private_key_jwt"];
    put(
        "introspection_endpoint_auth_methods_supported",
        serde_json::json!(confidential),
    );
    put(
        "introspection_endpoint_auth_signing_alg_values_supported",
        Value::Array(
            PRIVATE_KEY_JWT_ALGORITHMS
                .iter()
                .map(|alg| Value::String((*alg).to_string()))
                .collect(),
        ),
    );
    put(
        "revocation_endpoint_auth_methods_supported",
        serde_json::json!(confidential),
    );
    put(
        "revocation_endpoint_auth_signing_alg_values_supported",
        Value::Array(
            PRIVATE_KEY_JWT_ALGORITHMS
                .iter()
                .map(|alg| Value::String((*alg).to_string()))
                .collect(),
        ),
    );
    put("code_challenge_methods_supported", serde_json::json!(["S256"]));
    put("authorization_response_iss_parameter_supported", Value::Bool(true));
    put(
        "dpop_signing_alg_values_supported",
        Value::Array(
            DPOP_ALGORITHMS
                .iter()
                .map(|alg| Value::String((*alg).to_string()))
                .collect(),
        ),
    );
    put("backchannel_logout_supported", Value::Bool(true));
    put("backchannel_logout_session_supported", Value::Bool(true));
    Value::Object(document)
}

/// P3: the protected-resource document for the MCP resource.
pub fn protected_resource_metadata(mcp: &McpOAuth) -> Value {
    serde_json::json!({
        "resource": mcp.config.resource,
        "authorization_servers": [mcp.config.issuer],
        "bearer_methods_supported": ["header"],
        "dpop_signing_alg_values_supported": DPOP_ALGORITHMS,
        "scopes_supported": ["mcp:use"],
    })
}

async fn authorization_server_handler(
    State(mcp): State<Option<std::sync::Arc<McpOAuth>>>,
) -> Response {
    match &mcp {
        Some(mcp) => metadata_response(authorization_server_metadata(mcp)),
        None => feature_off_response(),
    }
}

async fn protected_resource_handler(
    State(mcp): State<Option<std::sync::Arc<McpOAuth>>>,
    OriginalUri(uri): OriginalUri,
    method: Method,
) -> Response {
    let Some(mcp) = &mcp else {
        return feature_off_response();
    };
    let path = uri.path();
    let resource_path = "/api/mcp";
    if path != "/.well-known/oauth-protected-resource"
        && path != format!("/.well-known/oauth-protected-resource{resource_path}")
    {
        return feature_off_response();
    }
    if method != Method::GET && method != Method::HEAD {
        let mut response = Response::new(axum::body::Body::empty());
        *response.status_mut() = axum::http::StatusCode::METHOD_NOT_ALLOWED;
        response.headers_mut().insert(
            header::ALLOW,
            HeaderValue::from_static("GET, HEAD"),
        );
        return response;
    }
    metadata_response(protected_resource_metadata(mcp))
}

/// The root discovery router (P1–P3).
pub fn metadata_router(mcp: Option<std::sync::Arc<McpOAuth>>) -> Router {
    Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            axum::routing::get(authorization_server_handler),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            any(protected_resource_handler),
        )
        .route(
            "/.well-known/oauth-protected-resource/{*rest}",
            any(protected_resource_handler),
        )
        .with_state(mcp)
}
