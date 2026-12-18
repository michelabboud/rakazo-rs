//! Client ID Metadata Documents (CON-29's sibling CON-31): the
//! client_id address rules (V1) and the document validation
//! (O1–O7). Host classification lives in `redirect_uri`; the
//! bounded fetcher in `client_document_fetch`.

use serde_json::{Map, Value};
use url::Url;

use super::keys::validate_public_jwks;
use super::redirect_uri::{
    INSECURE_REDIRECT_URI_MESSAGE, is_native_private_use, is_public_routable_host,
    is_reverse_domain_private_use, is_unparseable, resource_problem, syntax_problem,
};

/// U4/U3 routing predicate: parses as an https URL (nothing more).
pub fn is_cimd_candidate(client_id: &str) -> bool {
    Url::parse(client_id).is_ok_and(|url| url.scheme() == "https")
}

fn has_dot_segment(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'/' {
            i += 1;
            continue;
        }
        // One dot unit: '.' or '%2e' (any case).
        let dot_end = |start: usize| -> Option<usize> {
            if bytes.get(start) == Some(&b'.') {
                Some(start + 1)
            } else if bytes.get(start) == Some(&b'%')
                && bytes.get(start + 1).is_some_and(|b| *b == b'2')
                && bytes.get(start + 2).is_some_and(|b| b.eq_ignore_ascii_case(&b'e'))
            {
                Some(start + 3)
            } else {
                None
            }
        };
        if let Some(first_end) = dot_end(i + 1) {
            let after_first = dot_end(first_end).unwrap_or(first_end);
            match bytes.get(after_first) {
                None => return true,
                Some(b'/') | Some(b'#') | Some(b'?') => return true,
                _ => {}
            }
        }
        i += 1;
    }
    false
}

/// V1: the address rules in order; the problem text, if any.
pub fn validate_client_id_url(url: &str) -> Option<&'static str> {
    if has_dot_segment(url) {
        return Some("client_id URL MUST NOT contain dot segments");
    }
    if url.contains('#') {
        return Some("client_id URL MUST NOT contain a fragment");
    }
    let parsed = Url::parse(url).ok()?;
    if parsed.scheme() != "https" {
        return Some("client_id URL must use HTTPS");
    }
    let has_prefix = url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://");
    if !has_prefix || url.contains('\\') {
        return Some("client_id URL MUST use an explicit HTTPS authority form");
    }
    let authority_and_suffix = &url[8..];
    let delimiter = authority_and_suffix
        .bytes()
        .position(|byte| matches!(byte, b'/' | b'?' | b'#'));
    match delimiter {
        Some(0) => {
            return Some("client_id URL MUST use an explicit HTTPS authority form");
        }
        Some(index) if authority_and_suffix.as_bytes()[index] == b'/' => {}
        _ => return Some("client_id URL MUST contain an explicit path component"),
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some_and(|pass| !pass.is_empty())
    {
        return Some("client_id URL MUST NOT contain credentials");
    }
    if !is_public_routable_host(parsed.host_str().unwrap_or("")) {
        return Some("client_id URL must not target a private or reserved address");
    }
    None
}

/// V2: advisory warnings (logged by the fetcher).
pub fn client_id_url_warnings(url: &str) -> Vec<&'static str> {
    let Ok(parsed) = Url::parse(url) else {
        return vec![];
    };
    let mut warnings = Vec::new();
    if parsed.path() == "/" {
        warnings.push("client_id URL path / is NOT RECOMMENDED (§3)");
    }
    if parsed.query().is_some() {
        warnings.push("client_id URL SHOULD NOT contain a query string (§3)");
    }
    warnings
}

// ---------------------------------------------------------------------------
// The document (O1–O7)
// ---------------------------------------------------------------------------

const FORBIDDEN_FIELDS: &[&str] = &[
    "disabled",
    "client_secret",
    "client_secret_expires_at",
    "client_id_issued_at",
    "skip_consent",
    "enable_end_session",
    "require_pkce",
    "reference_id",
    "user_id",
    "resources",
    "clientSecret",
    "clientDiscoveryId",
    "skipConsent",
    "enableEndSession",
    "requirePKCE",
    "referenceId",
    "userId",
    "clientId",
    "applicationType",
    "tokenEndpointAuthMethod",
    "redirectUris",
    "postLogoutRedirectUris",
    "grantTypes",
    "responseTypes",
    "scopes",
    "expiresAt",
    "createdAt",
    "updatedAt",
    "softwareId",
    "softwareVersion",
    "softwareStatement",
    "backchannelLogoutUri",
    "backchannelLogoutSessionRequired",
    "jwksUri",
    "dpopBoundAccessTokens",
    "subjectType",
];

const METADATA_RESERVED_FIELDS: &[&str] = &[
    // Record field names.
    "clientId", "clientSecret", "clientDiscoveryId", "disabled", "scopes",
    "clientCredentialsScopes", "userId", "createdAt", "updatedAt", "expiresAt",
    "name", "uri", "icon", "contacts", "tos", "policy", "softwareId",
    "softwareVersion", "softwareStatement", "redirectUris",
    "postLogoutRedirectUris", "backchannelLogoutUri",
    "backchannelLogoutSessionRequired", "tokenEndpointAuthMethod", "grantTypes",
    "responseTypes", "applicationType", "jwks", "jwksUri", "requirePKCE",
    "dpopBoundAccessTokens", "skipConsent", "enableEndSession", "subjectType",
    "referenceId", "metadata",
    // Wire field names.
    "client_id", "client_secret", "client_secret_expires_at", "scope", "user_id",
    "client_id_issued_at", "application_type", "disabled",
    "client_credentials_scopes", "public", "type", "resources",
];

/// A schema-validated metadata document (O2 output, O7 applied).
#[derive(Clone, Debug, Default)]
pub struct CimDocument {
    pub redirect_uris: Option<Vec<String>>,
    pub scope: Option<String>,
    pub client_name: Option<String>,
    pub client_uri: Option<String>,
    pub logo_uri: Option<String>,
    pub contacts: Option<Vec<String>>,
    pub tos_uri: Option<String>,
    pub policy_uri: Option<String>,
    pub software_id: Option<String>,
    pub software_version: Option<String>,
    pub software_statement: Option<String>,
    pub post_logout_redirect_uris: Option<Vec<String>>,
    pub backchannel_logout_uri: Option<String>,
    pub backchannel_logout_session_required: Option<bool>,
    pub token_endpoint_auth_method: String,
    pub jwks: Option<Value>,
    pub jwks_uri: Option<String>,
    pub grant_types: Option<Vec<String>>,
    pub response_types: Option<Vec<String>>,
    pub application_type: Option<String>,
    pub subject_type: Option<String>,
    pub dpop_bound_access_tokens: Option<bool>,
    pub resources: Option<Vec<String>>,
    pub client_id: String,
    /// The document's own `metadata` member with reserved names
    /// stripped; `None` when absent or empty after stripping.
    pub metadata_member: Option<Value>,
}

fn received_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn type_error(_path: &str, expected: &str, received: &Value) -> String {
    format!("Invalid input: expected {expected}, received {}", received_name(received))
}

struct SchemaWalk<'a> {
    body: &'a Map<String, Value>,
}

impl SchemaWalk<'_> {
    fn string(&self, field: &str) -> Result<Option<String>, String> {
        match self.body.get(field) {
            None => Ok(None),
            Some(value) => value
                .as_str()
                .map(|text| Some(text.to_string()))
                .ok_or_else(|| type_error(field, "string", value)),
        }
    }

    fn boolean(&self, field: &str) -> Result<Option<bool>, String> {
        match self.body.get(field) {
            None => Ok(None),
            Some(value) => value
                .as_bool()
                .map(Some)
                .ok_or_else(|| type_error(field, "boolean", value)),
        }
    }

    fn array<'a>(&self, field: &str, value: &'a Value) -> Result<&'a Vec<Value>, String> {
        match value {
            Value::Array(items) => Ok(items),
            other => Err(problem(field, type_error(field, "array", other))),
        }
    }

    fn nonempty(&self, field: &str, items: &[Value]) -> Result<(), String> {
        if items.is_empty() {
            return Err("Too small: expected array to have >=1 items".to_string());
        }
        let _ = field;
        Ok(())
    }
}

fn problem(path: &str, message: impl Into<String>) -> String {
    format!("{path}: {}", message.into())
}

fn string_list(
    field: &str,
    items: &[Value],
    trim: bool,
    min_length: bool,
) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let path = format!("{field}.{index}");
        let Some(text) = item.as_str() else {
            return Err(problem(&path, type_error(&path, "string", item)));
        };
        let text = if trim { text.trim().to_string() } else { text.to_string() };
        if min_length && text.is_empty() {
            return Err(problem(
                &path,
                "Too small: expected string to have >=1 characters",
            ));
        }
        out.push(text);
    }
    Ok(out)
}

fn uri_list(field: &str, items: &[Value]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let path = format!("{field}.{index}");
        let Some(text) = item.as_str() else {
            return Err(problem(&path, type_error(&path, "string", item)));
        };
        if is_unparseable(text) {
            return Err(problem(&path, "Invalid URL"));
        }
        if let Some(text_problem) = syntax_problem(text) {
            return Err(problem(&path, text_problem));
        }
        out.push(text.to_string());
    }
    Ok(out)
}

fn safe_url_problem(text: &str) -> Option<String> {
    if is_unparseable(text) {
        return Some("Invalid URL".to_string());
    }
    if let Some(problem) = syntax_problem(text) {
        return Some(problem.to_string());
    }
    let parsed = Url::parse(text).ok()?;
    if parsed.scheme() == "http" && !super::redirect_uri::is_loopback_host(parsed.host_str().unwrap_or("")) {
        return Some(INSECURE_REDIRECT_URI_MESSAGE.to_string());
    }
    None
}

/// O2: the metadata schema walk (registration fields, then the
/// document's own identifier fields), first problem in schema order.
fn schema_walk(body: &Map<String, Value>) -> Result<CimDocument, String> {
    let walk = SchemaWalk { body };
    let mut doc = CimDocument::default();
    if let Some(value) = body.get("redirect_uris") {
        let items = walk.array("redirect_uris", value)?;
        walk.nonempty("redirect_uris", items).map_err(|m| problem("redirect_uris", m))?;
        doc.redirect_uris = Some(uri_list("redirect_uris", items)?);
    }
    doc.scope = walk.string("scope").map_err(|m| problem("scope", m))?;
    if let Some(name) = walk.string("client_name").map_err(|m| problem("client_name", m))? {
        if name.trim().is_empty() {
            return Err(problem("client_name", "client_name cannot be empty"));
        }
        doc.client_name = Some(name);
    }
    doc.client_uri = walk.string("client_uri").map_err(|m| problem("client_uri", m))?;
    doc.logo_uri = walk.string("logo_uri").map_err(|m| problem("logo_uri", m))?;
    if let Some(value) = body.get("contacts") {
        let items = walk.array("contacts", value)?;
        walk.nonempty("contacts", items).map_err(|m| problem("contacts", m))?;
        doc.contacts = Some(string_list("contacts", items, false, true)?);
    }
    doc.tos_uri = walk.string("tos_uri").map_err(|m| problem("tos_uri", m))?;
    doc.policy_uri = walk.string("policy_uri").map_err(|m| problem("policy_uri", m))?;
    doc.software_id = walk.string("software_id").map_err(|m| problem("software_id", m))?;
    doc.software_version = walk
        .string("software_version")
        .map_err(|m| problem("software_version", m))?;
    doc.software_statement = walk
        .string("software_statement")
        .map_err(|m| problem("software_statement", m))?;
    if let Some(value) = body.get("post_logout_redirect_uris") {
        let items = walk.array("post_logout_redirect_uris", value)?;
        walk.nonempty("post_logout_redirect_uris", items)
            .map_err(|m| problem("post_logout_redirect_uris", m))?;
        doc.post_logout_redirect_uris = Some(uri_list("post_logout_redirect_uris", items)?);
    }
    if let Some(uri) = walk
        .string("backchannel_logout_uri")
        .map_err(|m| problem("backchannel_logout_uri", m))?
    {
        if let Some(text_problem) = safe_url_problem(&uri) {
            return Err(problem("backchannel_logout_uri", text_problem));
        }
        doc.backchannel_logout_uri = Some(uri);
    }
    doc.backchannel_logout_session_required = walk
        .boolean("backchannel_logout_session_required")
        .map_err(|m| problem("backchannel_logout_session_required", m))?;
    if let Some(method) = walk
        .string("token_endpoint_auth_method")
        .map_err(|m| problem("token_endpoint_auth_method", m))?
    {
        let trimmed = method.trim().to_string();
        if trimmed.is_empty() {
            return Err(problem(
                "token_endpoint_auth_method",
                "Too small: expected string to have >=1 characters",
            ));
        }
        doc.token_endpoint_auth_method = trimmed;
    }
    if let Some(jwks) = body.get("jwks") {
        doc.jwks = Some(schema_jwks(jwks)?);
    }
    doc.jwks_uri = walk.string("jwks_uri").map_err(|m| problem("jwks_uri", m))?;
    if let Some(value) = body.get("grant_types") {
        let items = walk.array("grant_types", value)?;
        walk.nonempty("grant_types", items).map_err(|m| problem("grant_types", m))?;
        doc.grant_types = Some(string_list("grant_types", items, true, true)?);
    }
    if let Some(value) = body.get("response_types") {
        let items = walk.array("response_types", value)?;
        let mut out = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            if item.as_str() != Some("code") {
                let path = format!("response_types.{index}");
                return Err(problem(&path, "Invalid input: expected \"code\""));
            }
            out.push("code".to_string());
        }
        doc.response_types = Some(out);
    }
    doc.application_type = enum_field(body, "application_type", &["web", "native"])?;
    doc.subject_type = enum_field(body, "subject_type", &["public", "pairwise"])?;
    doc.dpop_bound_access_tokens = walk
        .boolean("dpop_bound_access_tokens")
        .map_err(|m| problem("dpop_bound_access_tokens", m))?;
    if let Some(value) = body.get("resources") {
        let items = walk.array("resources", value)?;
        let mut out = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let path = format!("resources.{index}");
            let Some(text) = item.as_str() else {
                return Err(problem(&path, type_error(&path, "string", item)));
            };
            if let Some(text_problem) = resource_problem(text) {
                return Err(problem(&path, text_problem));
            }
            out.push(text.to_string());
        }
        doc.resources = Some(out);
    }
    match body.get("client_id") {
        None => {
            return Err(problem(
                "client_id",
                "Invalid input: expected string, received undefined",
            ));
        }
        Some(Value::String(text)) => {
            if text.trim().is_empty() {
                return Err(problem("client_id", "client_id cannot be empty"));
            }
            doc.client_id = text.clone();
        }
        Some(other) => {
            return Err(problem("client_id", type_error("client_id", "string", other)));
        }
    }
    if let Some(value) = body.get("client_secret") {
        value
            .as_str()
            .ok_or_else(|| problem("client_secret", type_error("client_secret", "string", value)))?;
    }
    for field in ["client_secret_expires_at", "client_id_issued_at"] {
        if let Some(value) = body.get(field) {
            check_count(value).map_err(|m| problem(field, m))?;
        }
    }
    if let Some(Value::Object(metadata)) = body.get("metadata") {
        let kept: Map<String, Value> = metadata
            .iter()
            .filter(|(name, _)| !METADATA_RESERVED_FIELDS.contains(&name.as_str()))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        if !kept.is_empty() {
            doc.metadata_member = Some(Value::Object(kept));
        }
    }
    Ok(doc)
}

fn check_count(value: &Value) -> Result<(), String> {
    let Value::Number(number) = value else {
        return Err(format!(
            "Invalid input: expected number, received {}",
            received_name(value)
        ));
    };
    let Some(float) = number.as_f64() else {
        return Err(format!(
            "Invalid input: expected number, received {}",
            received_name(value)
        ));
    };
    if float.fract() != 0.0 {
        return Err("Invalid input: expected int, received number".to_string());
    }
    if float < 0.0 {
        return Err("Too small: expected number to be >=0".to_string());
    }
    Ok(())
}

fn enum_field(
    body: &Map<String, Value>,
    field: &str,
    allowed: &[&str],
) -> Result<Option<String>, String> {
    match body.get(field) {
        None => Ok(None),
        Some(Value::String(text)) if allowed.contains(&text.as_str()) => {
            Ok(Some(text.clone()))
        }
        Some(_) => Err(problem(
            field,
            format!(
                "Invalid option: expected one of {}",
                allowed
                    .iter()
                    .map(|value| format!("\"{value}\""))
                    .collect::<Vec<_>>()
                    .join("|")
            ),
        )),
    }
}

fn schema_jwks(jwks: &Value) -> Result<Value, String> {
    let Value::Object(object) = jwks else {
        return Err(problem("jwks", type_error("jwks", "object", jwks)));
    };
    let Some(keys) = object.get("keys") else {
        return Err(problem(
            "jwks.keys",
            "Invalid input: expected array, received undefined",
        ));
    };
    let Value::Array(items) = keys else {
        return Err(problem("jwks.keys", type_error("jwks.keys", "array", keys)));
    };
    if items.is_empty() {
        return Err(problem(
            "jwks.keys",
            "Too small: expected array to have >=1 items",
        ));
    }
    for (index, item) in items.iter().enumerate() {
        if !item.is_object() {
            let path = format!("jwks.keys.{index}");
            return Err(problem(&path, type_error(&path, "object", item)));
        }
    }
    Ok(serde_json::json!({ "keys": items }))
}

const REDIRECT_URIS_TEXT: &str =
    "redirect_uris must be a non-empty array of absolute HTTP(S) or private-use URIs";

/// O1–O7: validate one fetched document for `client_id_url`.
/// The error is the full `error_description` text.
pub fn validate_cimd_metadata(
    client_id_url: &str,
    raw: &Value,
) -> Result<(CimDocument, Vec<&'static str>), String> {
    let object = match raw {
        Value::Object(object) => object,
        Value::Array(_) => {
            return Err(
                "metadata document: Invalid input: expected object, received array"
                    .to_string(),
            );
        }
        _ => return Err("metadata document is not a JSON object".to_string()),
    };
    for field in object.keys() {
        if FORBIDDEN_FIELDS.contains(&field.as_str()) {
            return Err(format!("metadata document MUST NOT contain \"{field}\""));
        }
    }
    let mut doc = schema_walk(object)?;
    if doc.client_id != client_id_url {
        return Err(format!(
            "client_id \"{}\" does not match the metadata document URL",
            doc.client_id
        ));
    }
    if doc.client_name.as_deref().is_none_or(|name| name.trim().is_empty()) {
        return Err("client_name must be a non-empty string".to_string());
    }
    if doc.backchannel_logout_uri.is_some() {
        return Err("metadata document MUST NOT contain \"backchannel_logout_uri\"".to_string());
    }
    if doc.backchannel_logout_session_required.is_some() {
        return Err(
            "metadata document MUST NOT contain \"backchannel_logout_session_required\""
                .to_string(),
        );
    }
    let method = doc.token_endpoint_auth_method.clone();
    match method.as_str() {
        "" => {}
        "client_secret_post" | "client_secret_basic" | "client_secret_jwt" => {
            return Err(format!(
                "symmetric auth method \"{method}\" is prohibited for Client ID \
                 Metadata Document clients"
            ));
        }
        "none" | "private_key_jwt" => {}
        _ => {
            return Err(
                "token_endpoint_auth_method must be \"none\" or \"private_key_jwt\" \
                 for Client ID Metadata Document clients"
                    .to_string(),
            );
        }
    }
    if method == "private_key_jwt" && doc.jwks.is_none() && doc.jwks_uri.is_none() {
        return Err(
            "private_key_jwt requires either jwks or jwks_uri in the metadata document"
                .to_string(),
        );
    }
    if let Some(jwks) = &doc.jwks
        && validate_public_jwks(jwks).is_err()
    {
        return Err("jwks must contain only structurally valid public keys".to_string());
    }
    if let Some(jwks_uri) = &doc.jwks_uri {
        let parsed = Url::parse(jwks_uri);
        match &parsed {
            Err(_) => return Err("jwks_uri must be a valid URL".to_string()),
            Ok(uri) => {
                if !uri.username().is_empty()
                    || uri.password().is_some_and(|pass| !pass.is_empty())
                {
                    return Err("jwks_uri must not contain credentials".to_string());
                }
                if jwks_uri.contains('#') {
                    return Err("jwks_uri must not contain a fragment".to_string());
                }
            }
        }
    }
    if doc.redirect_uris.is_none() {
        return Err(REDIRECT_URIS_TEXT.to_string());
    }
    if let Some(uris) = &doc.redirect_uris {
        let all_absolute = uris.iter().all(|uri| {
            Url::parse(uri).is_ok_and(|parsed| {
                parsed.scheme() == "http"
                    || parsed.scheme() == "https"
                    || is_native_private_use(&parsed)
            })
        });
        if !all_absolute {
            return Err(REDIRECT_URIS_TEXT.to_string());
        }
    }
    for (field, value) in [
        ("client_uri", &doc.client_uri),
        ("logo_uri", &doc.logo_uri),
        ("tos_uri", &doc.tos_uri),
        ("policy_uri", &doc.policy_uri),
    ] {
        let Some(text) = value else { continue };
        let parsed = Url::parse(text).map_err(|_| format!("{field} is not a valid URL"))?;
        if parsed.scheme() != "https" && parsed.scheme() != "http" {
            return Err(format!("{field} must use HTTP(S)"));
        }
        if !parsed.username().is_empty()
            || parsed.password().is_some_and(|pass| !pass.is_empty())
        {
            return Err(format!("{field} must not contain credentials"));
        }
        if !is_public_routable_host(parsed.host_str().unwrap_or("")) {
            return Err(format!(
                "{field} must not point to a private or reserved address"
            ));
        }
    }
    if let Some(values) = &doc.post_logout_redirect_uris {
        let client_origin = Url::parse(client_id_url)
            .map(|url| url.origin().ascii_serialization())
            .map_err(|_| "client_id is not a valid URL".to_string())?;
        for value in values {
            let uri = Url::parse(value).map_err(|_| {
                format!("post_logout_redirect_uris contains an invalid URL: \"{value}\"")
            })?;
            let scheme = uri.scheme();
            let private_use = is_native_private_use(&uri);
            if scheme != "https" && scheme != "http" && !private_use {
                return Err(
                    "all values for post_logout_redirect_uris must use HTTP(S) or a \
                     private-use scheme"
                        .to_string(),
                );
            }
            if private_use && is_reverse_domain_private_use(&uri) {
                continue;
            }
            let localhost_allowed = (scheme == "http" || scheme == "https")
                && super::redirect_uri::is_loopback_host(uri.host_str().unwrap_or(""));
            if uri.origin().ascii_serialization() != client_origin && !localhost_allowed {
                return Err(format!(
                    "post_logout_redirect_uris value \"{value}\" must have the same \
                     origin as client_id ({client_origin})"
                ));
            }
        }
    }
    if doc.token_endpoint_auth_method.is_empty() {
        doc.token_endpoint_auth_method = "none".to_string();
    }
    let warnings = client_id_url_warnings(client_id_url);
    Ok((doc, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn v1_table() {
        let cases: &[(&str, Option<&str>)] = &[
            ("https://example.com/client", None),
            (
                "https://example.com/a/../b",
                Some("client_id URL MUST NOT contain dot segments"),
            ),
            (
                "https://example.com/%2e%2e/x",
                Some("client_id URL MUST NOT contain dot segments"),
            ),
            (
                "https://example.com/%2E/x",
                Some("client_id URL MUST NOT contain dot segments"),
            ),
            (
                "https://example.com/x#frag",
                Some("client_id URL MUST NOT contain a fragment"),
            ),
            ("http://example.com/client", Some("client_id URL must use HTTPS")),
            (
                "https:/example.com/client",
                Some("client_id URL MUST use an explicit HTTPS authority form"),
            ),
            (
                "https:///client",
                Some("client_id URL MUST use an explicit HTTPS authority form"),
            ),
            (
                "https://example.com",
                Some("client_id URL MUST contain an explicit path component"),
            ),
            (
                "https://example.com?x=1",
                Some("client_id URL MUST contain an explicit path component"),
            ),
            (
                "https://user@example.com/c",
                Some("client_id URL MUST NOT contain credentials"),
            ),
            (
                "https://127.0.0.1/c",
                Some("client_id URL must not target a private or reserved address"),
            ),
            (
                "https://10.0.0.5/c",
                Some("client_id URL must not target a private or reserved address"),
            ),
            (
                "https://[::1]/c",
                Some("client_id URL must not target a private or reserved address"),
            ),
            (
                "https://metadata.google.internal/c",
                Some("client_id URL must not target a private or reserved address"),
            ),
            (
                "https://foo.localhost/c",
                Some("client_id URL must not target a private or reserved address"),
            ),
            ("https://example.com./c", None),
            (
                "https://example.com\\c",
                Some("client_id URL MUST use an explicit HTTPS authority form"),
            ),
        ];
        for (id, expected) in cases {
            assert_eq!(validate_client_id_url(id), *expected, "id: {id}");
        }
        assert!(is_cimd_candidate("https://example.com"));
        assert!(is_cimd_candidate("https:/example.com/x"));
        assert!(!is_cimd_candidate("http://example.com/x"));
        assert!(!is_cimd_candidate("not a url"));
        assert!(!is_cimd_candidate(""));
        assert_eq!(
            client_id_url_warnings("https://id.example/"),
            vec!["client_id URL path / is NOT RECOMMENDED (§3)"]
        );
        assert_eq!(
            client_id_url_warnings("https://id.example/meta?q=1"),
            vec!["client_id URL SHOULD NOT contain a query string (§3)"]
        );
    }

    const ID: &str = "https://id.example/meta";

    fn valid_doc() -> Value {
        json!({
            "client_id": ID,
            "client_name": "Doc Client",
            "redirect_uris": ["https://app.example.test/cb"],
        })
    }

    fn err_of(doc: &Value) -> String {
        validate_cimd_metadata(ID, doc).expect_err("invalid")
    }

    #[test]
    fn o_texts() {
        assert_eq!(
            validate_cimd_metadata(ID, &json!("x")).err().unwrap(),
            "metadata document is not a JSON object"
        );
        assert_eq!(
            validate_cimd_metadata(ID, &json!([])).err().unwrap(),
            "metadata document: Invalid input: expected object, received array"
        );
        assert!(validate_cimd_metadata(ID, &valid_doc()).is_ok());

        let mut doc = valid_doc();
        doc["disabled"] = json!(true);
        assert_eq!(err_of(&doc), "metadata document MUST NOT contain \"disabled\"");

        let mut doc = valid_doc();
        doc["redirect_uris"] = json!("https://x.example/cb");
        assert_eq!(
            err_of(&doc),
            "redirect_uris: Invalid input: expected array, received string"
        );

        let mut doc = valid_doc();
        doc["client_id"] = json!("  ");
        assert_eq!(err_of(&doc), "client_id: client_id cannot be empty");

        let mut doc = valid_doc();
        doc.as_object_mut().unwrap().remove("client_id");
        assert_eq!(
            err_of(&doc),
            "client_id: Invalid input: expected string, received undefined"
        );

        // The count fields are server-owned: the forbidden-field
        // sweep (O1) answers before the schema ever sees them.
        let mut doc = valid_doc();
        doc["client_secret_expires_at"] = json!(-1);
        assert_eq!(
            err_of(&doc),
            "metadata document MUST NOT contain \"client_secret_expires_at\""
        );

        let mut doc = valid_doc();
        doc["client_id_issued_at"] = json!(1.5);
        assert_eq!(
            err_of(&doc),
            "metadata document MUST NOT contain \"client_id_issued_at\""
        );

        let mut doc = valid_doc();
        doc["response_types"] = json!(["token"]);
        assert_eq!(
            err_of(&doc),
            "response_types.0: Invalid input: expected \"code\""
        );

        let mut doc = valid_doc();
        doc["client_id"] = json!("https://id.example/other");
        assert_eq!(
            err_of(&doc),
            "client_id \"https://id.example/other\" does not match the metadata document URL"
        );

        let mut doc = valid_doc();
        doc.as_object_mut().unwrap().remove("client_name");
        assert_eq!(err_of(&doc), "client_name must be a non-empty string");

        let mut doc = valid_doc();
        doc["backchannel_logout_uri"] = json!("https://app.example.test/out");
        assert_eq!(
            err_of(&doc),
            "metadata document MUST NOT contain \"backchannel_logout_uri\""
        );

        let mut doc = valid_doc();
        doc["token_endpoint_auth_method"] = json!("client_secret_basic");
        assert_eq!(
            err_of(&doc),
            "symmetric auth method \"client_secret_basic\" is prohibited for Client ID \
             Metadata Document clients"
        );

        let mut doc = valid_doc();
        doc["token_endpoint_auth_method"] = json!("bogus");
        assert_eq!(
            err_of(&doc),
            "token_endpoint_auth_method must be \"none\" or \"private_key_jwt\" for Client ID \
             Metadata Document clients"
        );

        let mut doc = valid_doc();
        doc["token_endpoint_auth_method"] = json!("private_key_jwt");
        assert_eq!(
            err_of(&doc),
            "private_key_jwt requires either jwks or jwks_uri in the metadata document"
        );

        let mut doc = valid_doc();
        doc["jwks"] = json!({"keys": [{"kty": "RSA", "n": "AA", "e": "AQAB", "d": "AA"}]});
        assert_eq!(
            err_of(&doc),
            "jwks must contain only structurally valid public keys"
        );

        let mut doc = valid_doc();
        doc.as_object_mut().unwrap().remove("redirect_uris");
        assert_eq!(
            err_of(&doc),
            "redirect_uris must be a non-empty array of absolute HTTP(S) or private-use URIs"
        );

        let mut doc = valid_doc();
        doc["redirect_uris"] = json!(["javascript:alert(1)"]);
        assert_eq!(
            err_of(&doc),
            "redirect_uris.0: URL cannot use javascript:, data:, or vbscript: scheme"
        );

        let mut doc = valid_doc();
        doc["redirect_uris"] = json!(["ftp://x.example/cb"]);
        assert_eq!(
            err_of(&doc),
            "redirect_uris must be a non-empty array of absolute HTTP(S) or private-use URIs"
        );

        let mut doc = valid_doc();
        doc["client_uri"] = json!("http://127.0.0.1/x");
        assert_eq!(
            err_of(&doc),
            "client_uri must not point to a private or reserved address"
        );

        let mut doc = valid_doc();
        doc["client_uri"] = json!("ftp://x.example/");
        assert_eq!(err_of(&doc), "client_uri must use HTTP(S)");

        let mut doc = valid_doc();
        doc["post_logout_redirect_uris"] = json!(["https://other.example/out"]);
        assert_eq!(
            err_of(&doc),
            "post_logout_redirect_uris value \"https://other.example/out\" must have the \
             same origin as client_id (https://id.example)"
        );

        let mut doc = valid_doc();
        doc["post_logout_redirect_uris"] = json!(["http://localhost/out"]);
        assert!(validate_cimd_metadata(ID, &doc).is_ok());

        let mut doc = valid_doc();
        doc["post_logout_redirect_uris"] = json!(["com.example.app:/out"]);
        assert!(validate_cimd_metadata(ID, &doc).is_ok());
    }
}
