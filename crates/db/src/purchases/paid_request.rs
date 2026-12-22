//! `paid_request` (BIL-18 Q): send a request, read
//! the server's payment ask, have the wallet owner
//! approve it, then send again with the payment.
//! Headers and body are sealed before asking and
//! never enter the effect log beyond a digest. TS
//! root: `packages/adapters/src/payments/
//! paid-request.ts`.

use std::future::Future;
use std::sync::Arc;
use std::pin::Pin;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use rakazo_adapters::safe_http::{SafeHttpError, SafeHttpRequest, SafeHttpResponse};
use rakazo_adapters::tools_executor::stable_json_value;
use rakazo_core::payment_wallet::{
    HttpPaymentAuthorization, PurchaseCredential, WalletError,
};
use rakazo_core::secret_values::redact_secrets;

use crate::secrets::{Cleanup, CleanupKind, PutOptions, clean_up_unsaved};

use super::fill::seal_once;
use super::service::url_host;
use super::{
    FETCH_TIMEOUT_MS, NOT_CONFIGURED, PurchaseAnswer, PurchaseError, PurchaseRun,
    PurchaseService, Result, purchase_view,
};

/// Response bytes kept from a paid request.
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// Response characters shown to the model.
pub const MAX_RESPONSE_CHARS: usize = 50_000;
/// Requests stop being asked above this amount.
pub const MAX_PAYMENT_MINOR_UNITS: i64 = 100_000_000;

/// The outcome: the tool result plus the secrets it
/// holds (the TS envelope's redactions).
#[derive(Clone, Debug, PartialEq)]
pub struct PaidOutcome {
    pub result: Value,
    pub redactions: Vec<String>,
}

impl PaidOutcome {
    fn plain(result: Value) -> Self {
        Self {
            result,
            redactions: Vec::new(),
        }
    }
    fn error(text: impl Into<String>) -> Self {
        Self::plain(json!({ "error": text.into() }))
    }
}

/// The secret-store record id for a sealed request.
pub fn purchase_request_record_id(operation_key: &str) -> String {
    format!("purchase-request:{operation_key}")
}

/// The parsed `paid_request` input: a new request,
/// or the approved purchase to spend.
#[derive(Clone, Debug, PartialEq)]
pub enum PaidRequestInput {
    Purchase(String),
    New(Box<NewPaidRequest>),
}

/// A new paid request.
#[derive(Clone, Debug, PartialEq)]
pub struct NewPaidRequest {
    pub url: String,
    pub method: String,
    pub headers: Option<Map<String, Value>>,
    pub body: Option<String>,
    pub reason: String,
}

const REFUSED_HEADERS: [&str; 11] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "host",
    "content-length",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "upgrade",
    "te",
    "trailer",
];

fn zod_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Validate `paid_request` input (the contract's
/// strict union), returning the joined error text.
pub fn parse_paid_request(args: &Value) -> std::result::Result<PaidRequestInput, String> {
    let Some(object) = args.as_object() else {
        return Err(format!("Expected object, received {}", zod_type_name(args)));
    };
    if object.contains_key("purchase") {
        if object.len() != 1 {
            return Err("Unrecognized key(s) in object".to_owned());
        }
        return match object.get("purchase") {
            Some(Value::String(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    Err("purchase: String must contain at least 1 character(s)".to_owned())
                } else if trimmed.chars().count() > 100 {
                    Err("purchase: String must contain at most 100 character(s)".to_owned())
                } else {
                    Ok(PaidRequestInput::Purchase(trimmed.to_owned()))
                }
            }
            Some(other) => Err(format!(
                "purchase: Expected string, received {}",
                zod_type_name(other)
            )),
            None => Err("purchase: Required".to_owned()),
        };
    }
    let mut issues: Vec<String> = Vec::new();
    let url = match object.get("url") {
        None => {
            issues.push("url: Required".to_owned());
            None
        }
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            let rest = trimmed.strip_prefix("https://");
            let authority = rest
                .and_then(|r| r.split(['/', '?', '#']).next())
                .unwrap_or("");
            if trimmed.chars().count() > 2048 {
                issues.push("url: String must contain at most 2048 character(s)".to_owned());
                None
            } else if rest.is_none() {
                if trimmed.contains("://") {
                    issues.push("url: Use an HTTPS URL".to_owned());
                    None
                } else {
                    issues.push("url: Invalid url".to_owned());
                    None
                }
            } else if authority.is_empty()
                || authority.contains('@')
                || trimmed.chars().any(char::is_whitespace)
            {
                issues.push("url: Use an HTTPS URL".to_owned());
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(other) => {
            issues.push(format!(
                "url: Expected string, received {}",
                zod_type_name(other)
            ));
            None
        }
    };
    let method = match object.get("method") {
        None | Some(Value::Null) => Some("GET".to_owned()),
        Some(Value::String(text)) => {
            let upper = text.trim().to_uppercase();
            if ["GET", "POST", "PUT", "PATCH", "DELETE"].contains(&upper.as_str()) {
                Some(upper)
            } else {
                issues.push(format!(
                    "method: Invalid enum value. Expected 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE', received '{upper}'"
                ));
                None
            }
        }
        Some(other) => {
            issues.push(format!(
                "method: Expected string, received {}",
                zod_type_name(other)
            ));
            None
        }
    };
    let headers = match object.get("headers") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            let mut ok = true;
            if map.len() > 20 {
                issues.push("headers: At most 20 headers".to_owned());
                ok = false;
            }
            for (key, value) in map {
                if key.is_empty()
                    || key.len() > 64
                    || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                {
                    issues.push(format!("headers.{key}: Use plain header names"));
                    ok = false;
                }
                if REFUSED_HEADERS.contains(&key.to_lowercase().as_str()) {
                    issues.push(
                        "headers: Credentials, cookies and connection headers can't be sent"
                            .to_owned(),
                    );
                    ok = false;
                }
                match value {
                    Value::String(text) => {
                        if text.chars().count() > 2048 {
                            issues.push(format!(
                                "headers.{key}: String must contain at most 2048 character(s)"
                            ));
                            ok = false;
                        } else if text.contains(['\r', '\n']) {
                            issues.push(format!("headers.{key}: Header values are one line"));
                            ok = false;
                        }
                    }
                    other => {
                        issues.push(format!(
                            "headers.{key}: Expected string, received {}",
                            zod_type_name(other)
                        ));
                        ok = false;
                    }
                }
            }
            if ok { Some(map.clone()) } else { None }
        }
        Some(other) => {
            issues.push(format!(
                "headers: Expected object, received {}",
                zod_type_name(other)
            ));
            None
        }
    };
    let body = match object.get("body") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            if text.chars().count() > 64 * 1024 {
                issues.push(
                    "body: String must contain at most 65536 character(s)".to_owned(),
                );
                None
            } else {
                Some(text.clone())
            }
        }
        Some(other) => {
            issues.push(format!(
                "body: Expected string, received {}",
                zod_type_name(other)
            ));
            None
        }
    };
    let reason = match object.get("reason") {
        None => {
            issues.push("reason: Required".to_owned());
            None
        }
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            let len = trimmed.chars().count();
            if len < 100 {
                issues.push("reason: String must contain at least 100 character(s)".to_owned());
                None
            } else if len > 1000 {
                issues.push("reason: String must contain at most 1000 character(s)".to_owned());
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(other) => {
            issues.push(format!(
                "reason: Expected string, received {}",
                zod_type_name(other)
            ));
            None
        }
    };
    if method.as_deref() == Some("GET") && body.is_some() {
        issues.push("body: A GET request has no body".to_owned());
    }
    let known = ["url", "method", "headers", "body", "reason"];
    let unknown: Vec<String> = object
        .keys()
        .filter(|key| !known.contains(&key.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        let quoted: Vec<String> = unknown.iter().map(|k| format!("'{k}'")).collect();
        issues.push(format!(
            "Unrecognized key(s) in object: {}",
            quoted.join(", ")
        ));
    }
    if !issues.is_empty() {
        return Err(issues.join("; "));
    }
    Ok(PaidRequestInput::New(Box::new(NewPaidRequest {
        url: url.unwrap(),
        method: method.unwrap(),
        headers,
        body,
        reason: reason.unwrap(),
    })))
}

/// The digest of headers and body the effect log
/// keeps (Q13): sha256 of their stable JSON.
pub fn request_digest(headers: Option<&Value>, body: Option<&Value>) -> String {
    let mut object = Map::new();
    if let Some(headers) = headers {
        object.insert("headers".to_owned(), headers.clone());
    }
    if let Some(body) = body {
        object.insert("body".to_owned(), body.clone());
    }
    let stable = stable_json_value(&Value::Object(object));
    let digest = Sha256::digest(stable.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// `paidRequestEffect`: the stored request shape —
/// headers and body replaced by their digest.
pub fn paid_request_effect(args: &Value) -> Value {
    let Some(object) = args.as_object() else {
        return args.clone();
    };
    if !object.contains_key("headers") && !object.contains_key("body") {
        return args.clone();
    }
    let mut out: Map<String, Value> = object
        .iter()
        .filter(|(key, _)| *key != "headers" && *key != "body")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    out.insert(
        "sealed".to_owned(),
        Value::String(request_digest(
            object.get("headers"),
            object.get("body"),
        )),
    );
    Value::Object(out)
}

/// `restorePaidRequest`: the live headers and body
/// into the approved rest, only when their digest is
/// the approved one (Q13).
pub fn restore_paid_request(approved: &Value, live: &Value) -> std::result::Result<Value, String> {
    let Some(sealed) = approved.get("sealed").and_then(Value::as_str) else {
        return Ok(approved.clone());
    };
    let digest = request_digest(live.get("headers"), live.get("body"));
    if digest != sealed {
        return Err("The request changed after approval. Call paid_request again.".to_owned());
    }
    let mut out: Map<String, Value> = approved
        .as_object()
        .map(|o| {
            o.iter()
                .filter(|(key, _)| *key != "sealed")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    if let Some(headers) = live.get("headers") {
        out.insert("headers".to_owned(), headers.clone());
    }
    if let Some(body) = live.get("body") {
        out.insert("body".to_owned(), body.clone());
    }
    Ok(Value::Object(out))
}

fn header_values(headers: &[(String, String)], name: &str) -> Option<String> {
    let values: Vec<&str> = headers
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

/// Secrets replaced before any cut; a body cut at
/// the byte limit loses a secret's leading part too.
pub fn hide_secrets(text: &str, secrets: &[String], cut_short: bool) -> String {
    let mut hidden = redact_secrets(text, secrets);
    if !cut_short {
        return hidden;
    }
    for secret in secrets {
        let chars: Vec<char> = secret.chars().collect();
        for length in (4..chars.len()).rev() {
            let prefix: String = chars[..length].iter().collect();
            if hidden.ends_with(&prefix) {
                let keep = hidden.len() - prefix.len();
                hidden.truncate(keep);
                break;
            }
        }
    }
    hidden
}

/// The response as untrusted text (Q12).
pub fn response_view(response: &SafeHttpResponse, secrets: &[String]) -> Value {
    let text = hide_secrets(
        &String::from_utf8_lossy(&response.body),
        secrets,
        response.truncated,
    );
    let truncated = response.truncated || text.chars().count() > MAX_RESPONSE_CHARS;
    let shown: String = text.chars().take(MAX_RESPONSE_CHARS).collect();
    let mut view = json!({
        "status": response.status.as_u16(),
        "body": shown,
    });
    if let Some(content_type) = header_values(&response.headers, "content-type") {
        view["contentType"] = json!(content_type);
    }
    let status = response.status.as_u16();
    if (300..400).contains(&status)
        && let Some(location) = header_values(&response.headers, "location")
    {
        view["location"] = json!(location);
    }
    if truncated {
        view["truncated"] = json!(true);
    }
    view
}

/// Hide secrets in every string of a payload (the
/// connector payload redaction).
pub fn redact_payload(value: &Value, secrets: &[String]) -> Value {
    if secrets.is_empty() {
        return value.clone();
    }
    match value {
        Value::String(text) => json!(redact_secrets(text, secrets)),
        Value::Array(items) => Value::Array(
            items.iter().map(|item| redact_payload(item, secrets)).collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                out.insert(
                    redact_secrets(key, secrets),
                    redact_payload(item, secrets),
                );
            }
            Value::Object(out)
        }
        Value::Number(number) => {
            let serialized = number.to_string();
            if redact_secrets(&serialized, secrets) != serialized {
                json!("[redacted]")
            } else {
                value.clone()
            }
        }
        Value::Bool(flag) => {
            let serialized = flag.to_string();
            if redact_secrets(&serialized, secrets) != serialized {
                json!("[redacted]")
            } else {
                value.clone()
            }
        }
        Value::Null => Value::Null,
    }
}

/// A stored request body for sending.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredRequest {
    pub url: String,
    pub method: String,
    pub headers: Map<String, Value>,
    pub body: Option<String>,
}

/// Sending one request (production: the safe fetch).
pub type PaidSendFuture =
    Pin<Box<dyn Future<Output = std::result::Result<SafeHttpResponse, SafeHttpError>> + Send>>;

fn request_failed(error: &SafeHttpError) -> Value {
    json!({ "error": error.to_string() })
}

fn origin_and_path(url: &str) -> (String, String) {
    let rest = url.strip_prefix("https://").unwrap_or(url);
    let (authority, tail) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    let path = tail
        .split(['?', '#'])
        .next()
        .unwrap_or("/")
        .to_owned();
    (format!("https://{authority}"), if path.is_empty() { "/".to_owned() } else { path })
}

fn provider_failed(kind: &'static str) -> PurchaseError {
    PurchaseError::ProviderFailed(kind)
}

async fn authorize_timeout<T>(
    future: rakazo_core::payment_wallet::WalletFuture<'_, T>,
) -> std::result::Result<T, WalletError> {
    crate::payment_wallets::with_provider_timeout(future, FETCH_TIMEOUT_MS).await
}

impl PurchaseService {
    /// `paid_request` (Q11): with `purchaseId`, spend
    /// that approved purchase; without, send once,
    /// ask the wallet about the server's ask, and
    /// send again with the payment.
    pub async fn execute_paid_request<F, Fut>(
        &self,
        run: &PurchaseRun,
        operation_key: &str,
        args: &Value,
        send: F,
    ) -> Result<PaidOutcome>
    where
        F: Fn(String, SafeHttpRequest) -> Fut + Send + Sync,
        Fut: Future<Output = std::result::Result<SafeHttpResponse, SafeHttpError>> + Send,
    {
        let Some(provider) = self.provider.clone() else {
            return Ok(PaidOutcome::error(NOT_CONFIGURED));
        };
        let input = match parse_paid_request(args) {
            Ok(input) => input,
            Err(text) => return Ok(PaidOutcome::error(text)),
        };
        if !provider
            .credentials()
            .contains(&rakazo_core::payment_wallet::PurchaseCredentialKind::HttpPayment)
        {
            return Ok(PaidOutcome::error(
                "The user's wallet can't pay HTTP requests.",
            ));
        }
        let input = match input {
            PaidRequestInput::Purchase(purchase_id) => {
                return self.pay_approved(run, &provider, &purchase_id, &send).await;
            }
            PaidRequestInput::New(input) => *input,
        };
        let stored = StoredRequest {
            url: input.url.clone(),
            method: input.method.clone(),
            headers: input.headers.clone().unwrap_or_default(),
            body: input.body.clone(),
        };
        let existing = super::rows::load_by_operation_key(&self.pool, operation_key).await?;
        if let Some(existing) = existing {
            return Ok(PaidOutcome::plain(purchase_view(&existing, None)));
        }
        let first = match Self::send_once(&stored, &send).await {
            Ok(response) => response,
            Err(error) => return Ok(PaidOutcome::plain(request_failed(&error))),
        };
        if first.status.as_u16() != 402 {
            return Ok(PaidOutcome::plain(response_view(&first, &[])));
        }
        let header = header_values(&first.headers, "www-authenticate");
        let challenge = match header {
            Some(header) => provider.read_http_payment_challenge(&header).await,
            None => return Ok(PaidOutcome::plain(response_view(&first, &[]))),
        };
        let challenge = match challenge {
            Ok(challenge) => challenge,
            Err(WalletError::Disconnected) => {
                return Ok(PaidOutcome::error(
                    WalletError::DISCONNECTED_TEXT,
                ));
            }
            Err(WalletError::Rejected(message)) => {
                return Ok(PaidOutcome::error(message));
            }
            Err(WalletError::Failed(kind)) => return Err(provider_failed(kind)),
        };
        let Some(challenge) = challenge else {
            let mut view = response_view_obj(&first);
            view["error"] = json!("The user's wallet can't pay what this request asks for.");
            return Ok(PaidOutcome::plain(view));
        };
        if challenge.amount > MAX_PAYMENT_MINOR_UNITS {
            let mut view = response_view_obj(&first);
            view["error"] = json!("The user's wallet can't pay what this request asks for.");
            return Ok(PaidOutcome::plain(view));
        }
        self.seal_and_create(run, operation_key, &provider, &challenge, &stored, &input)
            .await
    }

    async fn send_once<F, Fut>(
        stored: &StoredRequest,
        send: &F,
    ) -> std::result::Result<SafeHttpResponse, SafeHttpError>
    where
        F: Fn(String, SafeHttpRequest) -> Fut + Send + Sync,
        Fut: Future<Output = std::result::Result<SafeHttpResponse, SafeHttpError>> + Send,
    {
        let request = to_safe_request(stored, &[]);
        send(stored.url.clone(), request).await
    }

    /// Seal the request, then ask the wallet (Q14).
    async fn seal_and_create(
        &self,
        run: &PurchaseRun,
        operation_key: &str,
        provider: &Arc<dyn rakazo_core::payment_wallet::WalletProvider>,
        challenge: &rakazo_core::payment_wallet::HttpPaymentChallenge,
        stored: &StoredRequest,
        input: &NewPaidRequest,
    ) -> Result<PaidOutcome> {
        let record_id = purchase_request_record_id(operation_key);
        // The stored request object the approved
        // purchase carries (url and method ride
        // along for the resend).
        let mut stored_object = Map::new();
        stored_object.insert("url".to_owned(), Value::String(stored.url.clone()));
        stored_object.insert("method".to_owned(), Value::String(stored.method.clone()));
        if input.headers.is_some() {
            stored_object.insert("headers".to_owned(), Value::Object(stored.headers.clone()));
        }
        if let Some(body) = &stored.body {
            stored_object.insert("body".to_owned(), Value::String(body.clone()));
        }
        let sealed_for_row = Value::Object(stored_object).to_string();
        let sealed = self
            .secrets
            .put(
                &self.pool,
                &sealed_for_row,
                PutOptions {
                    record_id: Some(record_id.clone()),
                    ephemeral: false,
                },
            )
            .await
            .map_err(|_| PurchaseError::SecretUnavailable)?;
        let copy = Cleanup {
            kind: CleanupKind::PurchaseRequest,
            record_id: record_id.clone(),
            reference: sealed.reference.clone(),
        };
        let (origin, path) = origin_and_path(&stored.url);
        let hostname = url_host(&stored.url);
        let merchant_url = format!("{origin}{path}");
        let created = self
            .create_purchase(
                run,
                operation_key,
                PurchaseCredential::HttpPayment {
                    challenge: challenge.challenge.clone(),
                },
                challenge.amount,
                &challenge.currency,
                &input.reason,
                &hostname,
                &merchant_url,
                Some(challenge.challenge.clone()),
                Some(sealed.reference.clone()),
            )
            .await;
        let created = match created {
            Ok(created) => created,
            Err(error) => {
                clean_up_unsaved(&self.pool, &self.secrets, &copy).await;
                return Err(error);
            }
        };
        let _ = provider;
        let saved: Option<Option<String>> = sqlx::query_scalar(
            r#"SELECT "requestCiphertext" FROM purchases WHERE "operationKey" = $1"#,
        )
        .bind(operation_key)
        .fetch_optional(&self.pool)
        .await?;
        if saved.flatten().as_deref() != Some(sealed.reference.as_str()) {
            clean_up_unsaved(&self.pool, &self.secrets, &copy).await;
        }
        Ok(match created {
            PurchaseAnswer::View(value) => PaidOutcome::plain(value),
            PurchaseAnswer::ErrorText(text) => PaidOutcome::error(text),
        })
    }

    /// Spend an approved purchase (Q11 with an id).
    async fn pay_approved<F, Fut>(
        &self,
        run: &PurchaseRun,
        provider: &Arc<dyn rakazo_core::payment_wallet::WalletProvider>,
        purchase_id: &str,
        send: &F,
    ) -> Result<PaidOutcome>
    where
        F: Fn(String, SafeHttpRequest) -> Fut + Send + Sync,
        Fut: Future<Output = std::result::Result<SafeHttpResponse, SafeHttpError>> + Send,
    {
        let row = super::rows::find_bot_purchase(
            &self.pool,
            &run.space_id,
            &run.user_id,
            &run.bot_id,
            purchase_id,
        )
        .await?;
        let Some(mut row) = row else {
            return Ok(PaidOutcome::error("Unknown purchase."));
        };
        if row.credential_kind()
            != rakazo_core::payment_wallet::PurchaseCredentialKind::HttpPayment
            || row.request_ciphertext.is_none()
        {
            return Ok(PaidOutcome::error(
                "This purchase is not for a paid request. Check purchase_status.",
            ));
        }
        if row.status == "completed" || row.status == "failed" {
            return Ok(PaidOutcome::error(
                "This purchase was already used. To pay again, call paid_request with the request, which asks the user again.",
            ));
        }
        if row.status != "approved" {
            let snapshot = match self.fetch_purchase(provider, &row).await {
                Ok(snapshot) => snapshot,
                Err(error) => return super::service::answer_provider_error(error).map(|a| match a {
                    PurchaseAnswer::View(v) => PaidOutcome::plain(v),
                    PurchaseAnswer::ErrorText(t) => PaidOutcome::error(t),
                }),
            };
            row = self.record_seen_status(&row, &snapshot).await?;
            if row.status != "approved" {
                return Ok(PaidOutcome::plain(purchase_view(&row, None)));
            }
        }
        let load_result = self
            .secrets
            .load(
                row.request_ciphertext.clone().unwrap_or_default().as_str(),
                &purchase_request_record_id(&row.operation_key),
            )
            .await;
        let text = match load_result {
            Ok(text) => text,
            Err(_) => return Err(PurchaseError::SecretUnavailable),
        };
        let stored: StoredRequest = parse_stored_request(text.as_str())?;
        let first = match Self::send_once(&stored, send).await {
            Ok(response) => response,
            Err(error) => return Ok(PaidOutcome::plain(request_failed(&error))),
        };
        let header = header_values(&first.headers, "www-authenticate");
        if first.status.as_u16() != 402 || header.is_none() {
            let mut view = response_view_obj(&first);
            view["note"] = json!("The server did not ask for payment.");
            return Ok(PaidOutcome::plain(view));
        }
        let header = header.unwrap();
        let wallet = crate::payment_wallets::PaymentWalletService::new(
            self.pool.clone(),
            self.secrets.clone(),
            Some(provider.clone()),
        );
        let approved_challenge = row.payment_challenge.clone().unwrap_or_default();
        let remote_id = row.remote_id.clone();
        let authorization = wallet
            .with_wallet_credential(
                &crate::payment_wallets::WalletActor {
                    user_id: row.user_id.clone(),
                    space_id: row.space_id.clone(),
                },
                |credential| async move {
                    authorize_timeout(
                        provider.authorize_http_payment(
                            &credential,
                            &remote_id,
                            &approved_challenge,
                            &header,
                        ),
                    )
                    .await
                },
            )
            .await;
        let authorization: HttpPaymentAuthorization = match authorization {
            Ok(authorization) => authorization,
            Err(error) => {
                return super::service::answer_provider_error(error).map(|a| match a {
                    PurchaseAnswer::View(v) => PaidOutcome::plain(v),
                    PurchaseAnswer::ErrorText(t) => PaidOutcome::error(t),
                });
            }
        };
        let mut redactions: Vec<String> = authorization.secrets.clone();
        redactions.extend(
            authorization
                .headers
                .iter()
                .map(|(_, value)| value.clone()),
        );
        seal_once(
            self,
            &row,
            false,
            &serde_json::json!(redactions).to_string(),
        )
        .await?;
        // Single use: claim before sending the token.
        let claimed = sqlx::query(
            r#"UPDATE purchases SET status = 'completed', "wokenStatus" = 'completed', "nextPollAt" = NULL, "updatedAt" = clock_timestamp()
               WHERE id = $1 AND status = 'approved'"#,
        )
        .bind(&row.id)
        .execute(&self.pool)
        .await?;
        if claimed.rows_affected() == 0 {
            return Ok(PaidOutcome {
                result: json!({ "error": "This purchase was already used." }),
                redactions,
            });
        }
        let paid_request = to_safe_request(&stored, &authorization.headers);
        let paid = send(stored.url.clone(), paid_request).await;
        let paid = match paid {
            Ok(paid) => paid,
            Err(error) => {
                tracing::warn!("paid request did not finish: {}", error_kind_name(&error));
                return Ok(PaidOutcome {
                    result: json!({
                        "id": row.id,
                        "status": "completed",
                        "error": "The paid request did not finish, so it is unknown whether the payment went through. Ask the user before paying again."
                    }),
                    redactions,
                });
            }
        };
        let accepted = (200..300).contains(&paid.status.as_u16());
        if !accepted {
            sqlx::query(
                r#"UPDATE purchases SET status = 'failed', "wokenStatus" = 'failed', "updatedAt" = clock_timestamp()
                   WHERE id = $1 AND status = 'completed'"#,
            )
            .bind(&row.id)
            .execute(&self.pool)
            .await?;
        }
        let mut result = json!({
            "purchase": { "id": row.id, "status": if accepted { "completed" } else { "failed" } },
        });
        merge_response_view(&mut result, &paid, &redactions);
        if !accepted {
            result["note"] = json!(
                "The payment token is spent. To try again, call paid_request with the request, which asks the user again."
            );
        }
        let result = redact_payload(&result, &redactions);
        Ok(PaidOutcome { result, redactions })
    }
}

fn error_kind_name(error: &SafeHttpError) -> &'static str {
    match error {
        SafeHttpError::InvalidDestination => "InvalidDestination",
        SafeHttpError::RefusedAddress => "RefusedAddress",
        SafeHttpError::LookupFailed => "LookupFailed",
        SafeHttpError::DeadlineElapsed => "timeout",
        SafeHttpError::ClientBuildFailed => "ClientBuildFailed",
        SafeHttpError::RequestFailed => "RequestFailed",
        SafeHttpError::ResponseFailed => "ResponseFailed",
    }
}

fn response_view_obj(response: &SafeHttpResponse) -> Value {
    response_view(response, &[])
}

fn merge_response_view(target: &mut Value, response: &SafeHttpResponse, secrets: &[String]) {
    let view = response_view(response, secrets);
    if let (Some(target), Some(view)) = (target.as_object_mut(), view.as_object()) {
        for (key, value) in view {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn parse_stored_request(text: &str) -> Result<StoredRequest> {
    let value: Value = serde_json::from_str(text)
        .map_err(|_| PurchaseError::Internal("sealed paid request unreadable".to_owned()))?;
    let url = value
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let method = value
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_owned();
    let headers = value
        .get("headers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let body = value
        .get("body")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(StoredRequest {
        url,
        method,
        headers,
        body,
    })
}

fn to_safe_request(stored: &StoredRequest, payment: &[(String, String)]) -> SafeHttpRequest {
    let mut pairs: Vec<(String, String)> = stored
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().to_owned()))
        .collect();
    for (name, value) in payment {
        pairs.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        pairs.push((name.clone(), value.clone()));
    }
    SafeHttpRequest::from_parts(
        &stored.method,
        &pairs,
        stored.body.as_ref().map(|b| b.as_bytes().to_vec()),
    )
}
