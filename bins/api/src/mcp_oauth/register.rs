//! Dynamic client registration (CON-29 R1–R13): the anonymous
//! registration endpoint MCP clients use. Order matters: the mount
//! hook's forbidden fields first, then the request schema (first
//! problem wins), then the initial-access-token rules, then the
//! metadata checks, then one transaction for client + link.

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use rakazo_auth::mcp_oauth::MCP_SCOPES;
use ring::rand::SecureRandom as _;
use rakazo_db::mcp_oauth_clients::{NewOAuthClient, OAuthClientRow};

use super::error::{OAuthFailure, feature_off_response};
use super::keys::validate_public_jwks;
use super::redirect_uri::{
    ApplicationType, is_unparseable, resource_problem, syntax_problem,
    validate_client_redirect_uri, validate_post_logout_uri,
};
use super::{McpAuthState, McpOAuth};
use crate::auth_routes::optional_session_user;

const SUPPORTED_GRANTS: [&str; 2] = ["authorization_code", "refresh_token"];
const SUPPORTED_AUTH_METHODS: [&str; 4] = [
    "none",
    "client_secret_basic",
    "client_secret_post",
    "private_key_jwt",
];
const LETTERS: &[u8; 52] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

fn icm(description: impl Into<String>) -> OAuthFailure {
    OAuthFailure::bad_request("invalid_client_metadata", description)
}

/// One schema problem (R4): the error code by field, the description
/// by the library's first-issue formatter.
fn problem(field: &str, description: String) -> OAuthFailure {
    let error = match field.split('.').next() {
        Some("redirect_uris" | "post_logout_redirect_uris") => "invalid_redirect_uri",
        Some("software_statement") => "invalid_software_statement",
        Some("resources") => "invalid_target",
        _ => "invalid_client_metadata",
    };
    OAuthFailure::bad_request(error, description)
}

fn type_problem(field: &str, expected: &str, received: &Value) -> OAuthFailure {
    if received.is_array() {
        problem(field, format!("{field} must not appear more than once"))
    } else {
        problem(field, format!("{field} must be a {expected}"))
    }
}

fn expect_string(body: &Map<String, Value>, field: &str) -> Result<Option<String>, OAuthFailure> {
    match body.get(field) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(other) => Err(type_problem(field, "string", other)),
    }
}

fn expect_bool(body: &Map<String, Value>, field: &str) -> Result<Option<bool>, OAuthFailure> {
    match body.get(field) {
        None => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(other) => Err(type_problem(field, "boolean", other)),
    }
}

fn expect_array<'a>(
    body: &'a Map<String, Value>,
    field: &str,
) -> Result<Option<&'a Vec<Value>>, OAuthFailure> {
    match body.get(field) {
        None => Ok(None),
        Some(Value::Array(items)) => Ok(Some(items)),
        Some(other) => Err(type_problem(field, "array", other)),
    }
}

fn require_nonempty_array(field: &str, items: &[Value]) -> Result<(), OAuthFailure> {
    if items.is_empty() {
        return Err(problem(
            field,
            format!("{field}: Too small: expected array to have >=1 items"),
        ));
    }
    Ok(())
}

fn string_items(
    field: &str,
    items: &[Value],
    trim: bool,
    min_length: bool,
) -> Result<Vec<String>, OAuthFailure> {
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let path = format!("{field}.{index}");
        let Value::String(text) = item else {
            return Err(type_problem(&path, "string", item));
        };
        let text = if trim { text.trim().to_string() } else { text.clone() };
        if min_length && text.is_empty() {
            return Err(problem(
                &path,
                format!("{path}: Too small: expected string to have >=1 characters"),
            ));
        }
        out.push(text);
    }
    Ok(out)
}

fn uri_items(field: &str, items: &[Value]) -> Result<Vec<String>, OAuthFailure> {
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let path = format!("{field}.{index}");
        let Value::String(text) = item else {
            return Err(type_problem(&path, "string", item));
        };
        if is_unparseable(text) {
            return Err(problem(&path, format!("{path}: Invalid URL")));
        }
        if let Some(text_problem) = syntax_problem(text) {
            return Err(problem(&path, format!("{path}: {text_problem}")));
        }
        out.push(text.clone());
    }
    Ok(out)
}

/// The schema-valid registration metadata (R3), transforms applied.
#[derive(Default)]
struct Registration {
    redirect_uris: Option<Vec<String>>,
    scope: Option<String>,
    client_name: Option<String>,
    client_uri: Option<String>,
    logo_uri: Option<String>,
    contacts: Option<Vec<String>>,
    tos_uri: Option<String>,
    policy_uri: Option<String>,
    software_id: Option<String>,
    software_version: Option<String>,
    software_statement: Option<String>,
    post_logout_redirect_uris: Option<Vec<String>>,
    backchannel_logout_session_required: Option<bool>,
    token_endpoint_auth_method: Option<String>,
    jwks: Option<Value>,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
    application_type: Option<String>,
    subject_type: Option<String>,
    dpop_bound_access_tokens: Option<bool>,
    resources: Option<Vec<String>>,
}

fn enum_string(
    body: &Map<String, Value>,
    field: &str,
    allowed: &[&str],
) -> Result<Option<String>, OAuthFailure> {
    match body.get(field) {
        None => Ok(None),
        Some(Value::String(text)) if allowed.contains(&text.as_str()) => {
            Ok(Some(text.clone()))
        }
        Some(Value::Array(_)) => Err(problem(
            field,
            format!("{field} must not appear more than once"),
        )),
        Some(_) => Err(problem(
            field,
            format!("{field} must be one of: {}", allowed.join(", ")),
        )),
    }
}

fn parse_registration(body: &Map<String, Value>) -> Result<Registration, OAuthFailure> {
    let mut reg = Registration::default();
    // Field order is the schema's; the first problem wins (R4).
    if let Some(items) = expect_array(body, "redirect_uris")? {
        require_nonempty_array("redirect_uris", items)?;
        reg.redirect_uris = Some(uri_items("redirect_uris", items)?);
    }
    reg.scope = expect_string(body, "scope")?;
    if let Some(name) = expect_string(body, "client_name")? {
        if name.trim().is_empty() {
            return Err(problem(
                "client_name",
                "client_name: client_name cannot be empty".to_string(),
            ));
        }
        reg.client_name = Some(name);
    }
    reg.client_uri = expect_string(body, "client_uri")?;
    reg.logo_uri = expect_string(body, "logo_uri")?;
    if let Some(items) = expect_array(body, "contacts")? {
        require_nonempty_array("contacts", items)?;
        reg.contacts = Some(string_items("contacts", items, false, true)?);
    }
    reg.tos_uri = expect_string(body, "tos_uri")?;
    reg.policy_uri = expect_string(body, "policy_uri")?;
    reg.software_id = expect_string(body, "software_id")?;
    reg.software_version = expect_string(body, "software_version")?;
    reg.software_statement = expect_string(body, "software_statement")?;
    if let Some(items) = expect_array(body, "post_logout_redirect_uris")? {
        require_nonempty_array("post_logout_redirect_uris", items)?;
        reg.post_logout_redirect_uris =
            Some(uri_items("post_logout_redirect_uris", items)?);
    }
    reg.backchannel_logout_session_required =
        expect_bool(body, "backchannel_logout_session_required")?;
    if let Some(method) = expect_string(body, "token_endpoint_auth_method")? {
        let trimmed = method.trim().to_string();
        if trimmed.is_empty() {
            return Err(problem(
                "token_endpoint_auth_method",
                "token_endpoint_auth_method: Too small: expected string to have \
                 >=1 characters"
                    .to_string(),
            ));
        }
        reg.token_endpoint_auth_method = Some(trimmed);
    }
    if let Some(jwks) = body.get("jwks") {
        reg.jwks = Some(parse_jwks(jwks)?);
    }
    if let Some(items) = expect_array(body, "grant_types")? {
        require_nonempty_array("grant_types", items)?;
        reg.grant_types = Some(string_items("grant_types", items, true, true)?);
    }
    if let Some(items) = expect_array(body, "response_types")? {
        let mut out = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            if item.as_str() != Some("code") {
                let path = format!("response_types.{index}");
                return Err(problem(&path, format!("{path} must be one of: code")));
            }
            out.push("code".to_string());
        }
        reg.response_types = Some(out);
    }
    reg.application_type = enum_string(body, "application_type", &["web", "native"])?;
    reg.subject_type = enum_string(body, "subject_type", &["public", "pairwise"])?;
    reg.dpop_bound_access_tokens = expect_bool(body, "dpop_bound_access_tokens")?;
    if let Some(items) = expect_array(body, "resources")? {
        let mut out = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let path = format!("resources.{index}");
            let Value::String(text) = item else {
                return Err(type_problem(&path, "string", item));
            };
            if let Some(text_problem) = resource_problem(text) {
                return Err(problem(&path, format!("{path}: {text_problem}")));
            }
            out.push(text.clone());
        }
        reg.resources = Some(out);
    }
    if body.contains_key("skip_consent") {
        return Err(problem(
            "skip_consent",
            "skip_consent: skip_consent cannot be set during dynamic client \
             registration"
                .to_string(),
        ));
    }
    Ok(reg)
}

fn parse_jwks(jwks: &Value) -> Result<Value, OAuthFailure> {
    let object = match jwks {
        Value::Object(object) => object,
        other => return Err(type_problem("jwks", "object", other)),
    };
    let Some(keys) = object.get("keys") else {
        return Err(problem("jwks.keys", "jwks.keys is required".to_string()));
    };
    let Value::Array(items) = keys else {
        return Err(type_problem("jwks.keys", "array", keys));
    };
    require_nonempty_array("jwks.keys", items)?;
    for (index, item) in items.iter().enumerate() {
        if !item.is_object() {
            let path = format!("jwks.keys.{index}");
            return Err(type_problem(&path, "object", item));
        }
    }
    Ok(serde_json::json!({ "keys": items }))
}

enum Bearer {
    Absent,
    Malformed,
    Present,
}

fn parse_bearer(headers: &HeaderMap) -> Bearer {
    let Some(value) = headers.get(header::AUTHORIZATION) else {
        return Bearer::Absent;
    };
    let Ok(text) = value.to_str() else {
        return Bearer::Malformed;
    };
    let mut parts = text.split_whitespace();
    match parts.next() {
        Some(scheme) if scheme.eq_ignore_ascii_case("bearer") => {}
        _ => return Bearer::Absent,
    }
    match (parts.next(), parts.next()) {
        (Some(_), None) => Bearer::Present,
        _ => Bearer::Malformed,
    }
}

fn bearer_challenge(status: u16, error: &'static str, description: &'static str) -> OAuthFailure {
    OAuthFailure::new(status, error, Some(description.to_string()))
        .with_header(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_str(&format!("Bearer error=\"{error}\""))
                .expect("static challenge"),
        )
        .with_header(
            header::HeaderName::from_static("access-control-expose-headers"),
            HeaderValue::from_static("WWW-Authenticate"),
        )
        .no_store()
}

fn random_letters(count: usize) -> String {
    let rng = ring::rand::SystemRandom::new();
    let mut out = String::with_capacity(count);
    let mut buffer = [0u8; 64];
    while out.len() < count {
        if rng.fill(&mut buffer).is_err() {
            // The OS source failed; fall back to a hashed counter so
            // generation still terminates (unreachable in practice).
            let digest = Sha256::digest(
                format!("{}:{}", out.len(), Utc::now().timestamp_nanos_opt().unwrap_or(0))
                    .as_bytes(),
            );
            buffer.copy_from_slice(&digest);
        }
        for byte in buffer {
            if byte >= 248 {
                continue;
            }
            out.push(LETTERS[(byte % 52) as usize] as char);
            if out.len() == count {
                break;
            }
        }
    }
    out
}

fn hash_secret(secret: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(secret.as_bytes()))
}

fn infer_application_type(redirect_uris: &[String]) -> ApplicationType {
    let native = redirect_uris.iter().any(|uri| {
        let parsed = url::Url::parse(uri);
        match parsed {
            Ok(url) => {
                url.scheme() != "http" && url.scheme() != "https"
                    || (url.scheme() == "http" && is_exact_loopback_raw(uri))
            }
            Err(_) => false,
        }
    });
    if native {
        ApplicationType::Native
    } else {
        ApplicationType::Web
    }
}

fn is_exact_loopback_raw(uri: &str) -> bool {
    // The raw-text hostname test (as-written localhost/127.0.0.1/[::1]).
    let Some(rest) = uri.get(7..) else {
        return false;
    };
    if !uri[..7].eq_ignore_ascii_case("http://") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(after) = hostport.strip_prefix('[') {
        match after.find(']') {
            Some(end) => format!("[{}]", &after[..end]),
            None => return false,
        }
    } else {
        hostport.split(':').next().unwrap_or(hostport).to_string()
    };
    matches!(host.to_ascii_lowercase().as_str(), "localhost" | "127.0.0.1" | "[::1]")
}

/// R12: the response document from the saved row, clear secret only
/// here. Null fields are left out; stored defaults (empty lists,
/// `disabled` false) are sent as stored.
fn registration_response(
    stored: &OAuthClientRow,
    clear_secret: Option<&str>,
    resources: &[String],
) -> Value {
    let mut out = Map::new();
    let mut put = |name: &str, value: Value| {
        out.insert(name.to_string(), value);
    };
    put("client_id", Value::String(stored.client_id.clone()));
    if let Some(secret) = clear_secret {
        put("client_secret", Value::String(secret.to_string()));
        put("client_secret_expires_at", Value::from(0));
    }
    put("scope", Value::String(stored.scopes.join(" ")));
    if let Some(user_id) = &stored.user_id {
        put("user_id", Value::String(user_id.clone()));
    }
    if let Some(created) = stored.created_at {
        put("client_id_issued_at", Value::from(created.timestamp()));
    }
    let optional = [
        ("client_name", &stored.name),
        ("client_uri", &stored.uri),
        ("logo_uri", &stored.icon),
        ("tos_uri", &stored.tos),
        ("policy_uri", &stored.policy),
    ];
    for (name, value) in optional {
        if let Some(value) = value {
            put(name, Value::String(value.clone()));
        }
    }
    put("contacts", serde_json::to_value(&stored.contacts).expect("strings"));
    if let Some(jwks) = &stored.jwks
        && let Ok(parsed) = serde_json::from_str::<Value>(jwks)
    {
        put("jwks", parsed);
    }
    if let Some(jwks_uri) = &stored.jwks_uri {
        put("jwks_uri", Value::String(jwks_uri.clone()));
    }
    let optional = [
        ("software_id", &stored.software_id),
        ("software_version", &stored.software_version),
        ("software_statement", &stored.software_statement),
    ];
    for (name, value) in optional {
        if let Some(value) = value {
            put(name, Value::String(value.clone()));
        }
    }
    put(
        "redirect_uris",
        serde_json::to_value(&stored.redirect_uris).expect("strings"),
    );
    put(
        "post_logout_redirect_uris",
        serde_json::to_value(&stored.post_logout_redirect_uris).expect("strings"),
    );
    if let Some(uri) = &stored.backchannel_logout_uri {
        put("backchannel_logout_uri", Value::String(uri.clone()));
    }
    if let Some(required) = stored.backchannel_logout_session_required {
        put("backchannel_logout_session_required", Value::Bool(required));
    }
    if let Some(method) = &stored.token_endpoint_auth_method {
        put("token_endpoint_auth_method", Value::String(method.clone()));
    }
    put(
        "grant_types",
        serde_json::to_value(&stored.grant_types).expect("strings"),
    );
    put(
        "response_types",
        serde_json::to_value(&stored.response_types).expect("strings"),
    );
    if let Some(application_type) = &stored.application_type {
        put("application_type", Value::String(application_type.clone()));
    }
    if let Some(disabled) = stored.disabled {
        put("disabled", Value::Bool(disabled));
    }
    if let Some(skip) = stored.skip_consent {
        put("skip_consent", Value::Bool(skip));
    }
    if let Some(enabled) = stored.enable_end_session {
        put("enable_end_session", Value::Bool(enabled));
    }
    if let Some(pkce) = stored.require_pkce {
        put("require_pkce", Value::Bool(pkce));
    }
    if let Some(dpop) = stored.dpop_bound_access_tokens {
        put("dpop_bound_access_tokens", Value::Bool(dpop));
    }
    if let Some(subject_type) = &stored.subject_type {
        put("subject_type", Value::String(subject_type.clone()));
    }
    if let Some(reference) = &stored.reference_id {
        put("reference_id", Value::String(reference.clone()));
    }
    if !resources.is_empty() {
        put(
            "resources",
            serde_json::to_value(resources).expect("strings"),
        );
    }
    Value::Object(out)
}

async fn try_register(
    mcp: &McpOAuth,
    store: &crate::auth_routes::AuthStore,
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<Response, OAuthFailure> {
    // Root body shape: missing body reads as an empty object; a
    // non-object or unparseable body is the root schema problem.
    let object: Map<String, Value> = if body.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Object(object)) => object,
            Ok(other) => {
                let received = match &other {
                    Value::Array(_) => "array",
                    Value::String(_) => "string",
                    Value::Number(_) => "number",
                    Value::Bool(_) => "boolean",
                    Value::Null => "null",
                    Value::Object(_) => unreachable!(),
                };
                return Err(icm(format!(
                    "Invalid input: expected object, received {received}"
                )));
            }
            Err(_) => return Err(icm("Invalid request.")),
        }
    };
    // R1: the mount hook runs before the schema.
    if object.contains_key("backchannel_logout_uri") || object.contains_key("jwks_uri") {
        return Err(OAuthFailure::new(400, "invalid_client_metadata", None));
    }
    let reg = parse_registration(&object)?;

    // R2: a session names the owner; without one a Bearer header is
    // an initial access token this deployment does not validate.
    let user_id = match optional_session_user(store, headers).await {
        Some(user) => Some(user.id),
        None => match parse_bearer(headers) {
            Bearer::Absent => None,
            Bearer::Malformed => {
                return Err(bearer_challenge(
                    400,
                    "invalid_request",
                    "Malformed initial access token Authorization header",
                ));
            }
            Bearer::Present => {
                return Err(bearer_challenge(
                    401,
                    "invalid_token",
                    "Invalid initial access token",
                ));
            }
        },
    };

    // R5: keep the grants this server has.
    let mut grant_types = reg.grant_types.clone();
    let mut response_types = reg.response_types.clone();
    if let Some(sent) = &reg.grant_types {
        let kept: Vec<String> = sent
            .iter()
            .filter(|grant| SUPPORTED_GRANTS.contains(&grant.as_str()))
            .cloned()
            .collect();
        if kept.is_empty() {
            return Err(icm(format!(
                "no mutually supported grant_type among {}",
                sent.join(", ")
            )));
        }
        if sent.iter().any(|grant| grant == "authorization_code")
            && !kept.iter().any(|grant| grant == "authorization_code")
        {
            response_types = None;
        }
        grant_types = Some(kept);
    }
    if user_id.is_none()
        && grant_types
            .as_deref()
            .is_some_and(|grants| grants.iter().any(|grant| grant == "client_credentials"))
    {
        return Err(icm("client_credentials grant requires authenticated registration"));
    }

    // R6 defaults.
    let auth_method = reg
        .token_endpoint_auth_method
        .clone()
        .unwrap_or_else(|| "client_secret_basic".to_string());
    let grants = grant_types.unwrap_or_else(|| vec!["authorization_code".to_string()]);
    let response_types: Option<Vec<String>> = response_types.or_else(|| {
        grants
            .iter()
            .any(|grant| grant == "authorization_code")
            .then(|| vec!["code".to_string()])
    });
    let application_type = match &reg.application_type {
        Some(text) if text == "native" => ApplicationType::Native,
        Some(_) => ApplicationType::Web,
        None => infer_application_type(reg.redirect_uris.as_deref().unwrap_or(&[])),
    };
    let requested_scope = reg
        .scope
        .clone()
        .unwrap_or_else(|| MCP_SCOPES.join(" "));

    // R7 checks, in the library's order.
    if !SUPPORTED_AUTH_METHODS.contains(&auth_method.as_str()) {
        return Err(icm(format!(
            "unsupported token_endpoint_auth_method {auth_method}"
        )));
    }
    let redirect_uris = reg.redirect_uris.clone().unwrap_or_default();
    if grants.iter().any(|grant| grant == "authorization_code") && redirect_uris.is_empty() {
        return Err(OAuthFailure::bad_request(
            "invalid_redirect_uri",
            "Redirect URIs are required for authorization_code and implicit grant types",
        ));
    }
    for uri in &redirect_uris {
        validate_client_redirect_uri(uri, application_type)
            .map_err(|text| OAuthFailure::bad_request("invalid_redirect_uri", text))?;
    }
    for uri in reg.post_logout_redirect_uris.as_deref().unwrap_or(&[]) {
        validate_post_logout_uri(uri)
            .map_err(|text| OAuthFailure::bad_request("invalid_redirect_uri", text))?;
    }
    let has_code_response = response_types
        .as_deref()
        .is_some_and(|types| types.iter().any(|kind| kind == "code"));
    if grants.iter().any(|grant| grant == "authorization_code") && !has_code_response {
        return Err(icm(
            "When 'authorization_code' grant type is used, 'code' response type \
             must be included",
        ));
    }
    if !grants.iter().any(|grant| grant == "authorization_code") && has_code_response {
        return Err(icm(
            "When 'code' response type is used, 'authorization_code' grant type \
             must be included",
        ));
    }
    if reg.subject_type.as_deref() == Some("pairwise") {
        return Err(icm("pairwise subject_type requires server pairwiseSecret configuration"));
    }
    for scope in requested_scope.split(' ').filter(|scope| !scope.is_empty()) {
        if !MCP_SCOPES.contains(&scope) {
            return Err(OAuthFailure::bad_request(
                "invalid_scope",
                format!("cannot request scope {scope}"),
            ));
        }
    }
    if let Some(jwks) = &reg.jwks {
        validate_public_jwks(jwks).map_err(|text| icm(text.to_string()))?;
    }
    if auth_method == "private_key_jwt" && reg.jwks.is_none() {
        return Err(icm("private_key_jwt requires either jwks or jwks_uri"));
    }

    // R10: only this deployment's resource may be named.
    for resource in reg.resources.as_deref().unwrap_or(&[]) {
        if resource != &mcp.config.resource {
            return Err(OAuthFailure::bad_request(
                "invalid_target",
                format!("requested resource {resource} is not allowed for client registration"),
            ));
        }
    }
    let resource_row = mcp.resource().await?;
    match &resource_row {
        None => {
            return Err(OAuthFailure::bad_request(
                "invalid_target",
                format!("requested resource {} does not exist", mcp.config.resource),
            ));
        }
        Some(row) if row.disabled == Some(true) => {
            return Err(OAuthFailure::bad_request(
                "invalid_target",
                format!("requested resource {} is disabled", mcp.config.resource),
            ));
        }
        _ => {}
    }

    // R11: mint ids and the stored secret outside the transaction.
    let client_id = random_letters(32);
    let needs_secret = matches!(
        auth_method.as_str(),
        "client_secret_basic" | "client_secret_post"
    );
    let clear_secret = needs_secret.then(|| random_letters(32));
    let stored_secret = clear_secret.as_deref().map(hash_secret);
    let issued_at = Utc::now().timestamp();
    let stamp = DateTime::from_timestamp(issued_at, 0).expect("current time");
    let new_client = NewOAuthClient {
        client_id: client_id.clone(),
        client_secret: stored_secret,
        client_discovery_id: None,
        subject_type: reg.subject_type.clone(),
        scopes: MCP_SCOPES.iter().map(|scope| scope.to_string()).collect(),
        user_id,
        created_at: stamp,
        updated_at: stamp,
        name: reg.client_name.clone(),
        uri: reg.client_uri.clone(),
        icon: reg.logo_uri.clone(),
        contacts: reg.contacts.clone().unwrap_or_default(),
        tos: reg.tos_uri.clone(),
        policy: reg.policy_uri.clone(),
        software_id: reg.software_id.clone(),
        software_version: reg.software_version.clone(),
        software_statement: reg.software_statement.clone(),
        redirect_uris: redirect_uris.clone(),
        post_logout_redirect_uris: reg
            .post_logout_redirect_uris
            .clone()
            .unwrap_or_default(),
        backchannel_logout_uri: None,
        backchannel_logout_session_required: reg.backchannel_logout_session_required,
        token_endpoint_auth_method: Some(auth_method.clone()),
        application_type: Some(application_type.as_str().to_string()),
        jwks: reg.jwks.as_ref().map(|jwks| jwks.to_string()),
        jwks_uri: None,
        grant_types: grants.clone(),
        response_types: response_types.clone().unwrap_or_default(),
        dpop_bound_access_tokens: Some(reg.dpop_bound_access_tokens.unwrap_or(false)),
    };
    let stored = rakazo_db::mcp_oauth_clients::insert_client_with_link(
        &mcp.pool,
        &new_client,
        Some(&mcp.config.resource),
    )
    .await
    .map_err(OAuthFailure::from)?;

    let mut response = (
        StatusCode::CREATED,
        axum::Json(registration_response(
            &stored,
            clear_secret.as_deref(),
            std::slice::from_ref(&mcp.config.resource),
        )),
    )
        .into_response()
        .no_store_headers();
    let _ = &mut response;

    // R13: best-effort pruning after success; a failure changes
    // nothing in the answer.
    if let Err(error) =
        rakazo_db::mcp_oauth_clients::prune_unused_clients(&mcp.pool, 100).await
    {
        tracing::warn!(error = %error, "pruning abandoned MCP client registrations failed");
    }
    Ok(response)
}

trait NoStoreHeaders {
    fn no_store_headers(self) -> Self;
}

impl NoStoreHeaders for Response {
    fn no_store_headers(mut self) -> Self {
        self.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
        self.headers_mut().insert(
            axum::http::header::PRAGMA,
            HeaderValue::from_static("no-cache"),
        );
        self
    }
}

/// `POST /api/auth/oauth2/register`.
pub async fn register_handler(
    State(state): State<McpAuthState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(mcp) = &state.mcp else {
        return feature_off_response();
    };
    match try_register(mcp, &state.store, &headers, &body).await {
        Ok(response) => response,
        Err(failure) => failure.no_store().into_response(),
    }
}
