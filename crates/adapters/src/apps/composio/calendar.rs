//! Connected-account calendars (CON-25): the
//! `ConnectedCalendars` trait MTG-10 consumes (defined
//! here, as CON-25's open point directs, exactly as
//! MTG-10's file describes), the shared types, and the
//! Composio provider over the proxy. Google and Outlook
//! handlers live in `calendar_google` / `calendar_outlook`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::apps::provider::{AppContext, AppError, CancelSignal, ConnectedAccount};

use super::accounts;
use super::client::ComposioClient;
use super::errors::{access_refusal, is_outage, redact_text};

pub const READ_ONLY_DETAIL: &str =
    "This calendar is read-only for the account; choose one it can edit.";
pub const PAGE_SIZE: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CalendarSource {
    Device,
    Connected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarRef {
    pub source: CalendarSource,
    pub account_id: String,
    pub calendar_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarInfo {
    pub source: CalendarSource,
    pub account_id: String,
    pub calendar_id: String,
    pub name: String,
    pub account_name: String,
    pub writable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarWindow {
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventTiming {
    pub all_day: bool,
    pub start: String,
    pub end: String,
    pub time_zone: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecurrenceDraft {
    pub frequency: String,
    pub interval: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventDraft {
    pub title: String,
    pub timing: EventTiming,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recurrence: Option<RecurrenceDraft>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum CalendarOperation {
    #[serde(rename = "list_calendars")]
    ListCalendars {
        input: ListCalendarsInput,
    },
    #[serde(rename = "list_calendar_events")]
    ListCalendarEvents {
        input: ListEventsInput,
    },
    #[serde(rename = "create_calendar_event")]
    CreateCalendarEvent {
        input: CreateEventInput,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListCalendarsInput {
    pub source: CalendarSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListEventsInput {
    pub calendar: CalendarRef,
    pub window: CalendarWindow,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateEventInput {
    pub calendar: CalendarRef,
    pub event: EventDraft,
}

impl CalendarOperation {
    pub fn action_name(&self) -> &'static str {
        match self {
            Self::ListCalendars { .. } => "list_calendars",
            Self::ListCalendarEvents { .. } => "list_calendar_events",
            Self::CreateCalendarEvent { .. } => "create_calendar_event",
        }
    }

    pub fn target_calendar(&self) -> Option<&CalendarRef> {
        match self {
            Self::ListCalendarEvents { input } => Some(&input.calendar),
            Self::CreateCalendarEvent { input } => Some(&input.calendar),
            Self::ListCalendars { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OccurrenceRecurrence {
    pub series_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exception: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarOccurrence {
    pub id: String,
    pub calendar: CalendarRef,
    pub title: String,
    pub start: String,
    pub end: String,
    pub all_day: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time_zone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recurrence: Option<OccurrenceRecurrence>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CalendarData {
    Calendars {
        calendars: Vec<CalendarInfo>,
        truncated: bool,
    },
    Events {
        events: Vec<CalendarOccurrence>,
        truncated: bool,
    },
    Created {
        id: String,
        calendar: CalendarRef,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalendarFailureStatus {
    Denied,
    Cancelled,
    Unavailable,
    Unsupported,
    Expired,
    Uncertain,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarFailure {
    pub status: CalendarFailureStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CalendarResponse {
    Ok(CalendarData),
    Failure(CalendarFailure),
}

impl CalendarResponse {
    pub fn unavailable() -> Self {
        Self::Failure(CalendarFailure {
            status: CalendarFailureStatus::Unavailable,
            detail: None,
        })
    }

    pub fn denied() -> Self {
        Self::Failure(CalendarFailure {
            status: CalendarFailureStatus::Denied,
            detail: None,
        })
    }

    pub fn uncertain() -> Self {
        Self::Failure(CalendarFailure {
            status: CalendarFailureStatus::Uncertain,
            detail: None,
        })
    }

    pub fn read_only() -> Self {
        Self::Failure(CalendarFailure {
            status: CalendarFailureStatus::Denied,
            detail: Some(READ_ONLY_DETAIL.to_string()),
        })
    }
}

/// The caller has checked the person; the provider checks
/// the account again (A1). One method, as MTG-10/H11-86
/// describes.
#[async_trait::async_trait]
pub trait ConnectedCalendars: Send + Sync {
    fn supports_calendar(&self, connection: &ConnectedAccount) -> bool;

    async fn calendar(
        &self,
        connection: &ConnectedAccount,
        operation: &CalendarOperation,
        write_key: &str,
        context: &AppContext,
    ) -> Result<CalendarResponse, AppError>;
}

pub fn supports_connected_calendar(connection: &ConnectedAccount) -> bool {
    matches!(
        accounts::slug_key(&connection.external_id).as_str(),
        "googlecalendar" | "outlook"
    )
}

/// SHA-256 hex of the write key (G3/O3).
pub fn write_key_hash(write_key: &str) -> String {
    let digest = Sha256::digest(write_key.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// P1: a calendar id that is `.`, `..`, or contains `/` or
/// `\` is refused; anything else is percent-encoded the
/// way `encodeURIComponent` encodes it.
pub fn path_segment(value: &str) -> Option<String> {
    if value == "." || value == ".." || value.contains('/') || value.contains('\\') {
        return None;
    }
    Some(encode_uri_component(value))
}

fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// One proxy parameter (query, header, or path entry).
#[derive(Clone, Debug)]
pub struct ProxyParam {
    pub in_kind: &'static str,
    pub name: String,
    pub value: String,
}

pub fn query_params(pairs: &[(&str, &str)]) -> Vec<ProxyParam> {
    pairs
        .iter()
        .map(|(name, value)| ProxyParam {
            in_kind: "query",
            name: name.to_string(),
            value: value.to_string(),
        })
        .collect()
}

#[derive(Clone, Debug)]
pub struct ProxyRequest {
    pub method: &'static str,
    pub endpoint: String,
    pub parameters: Vec<ProxyParam>,
    pub body: Option<Value>,
}

#[derive(Clone, Debug)]
pub struct ProxyAnswer {
    pub status: u16,
    pub data: Value,
}

pub enum CalendarCallError {
    /// Provider outage (A3): no answer, 408, 429, or 5xx.
    Outage,
    /// Anything else propagates (A3).
    Fatal(AppError),
}

fn shape_error(message: String) -> CalendarCallError {
    CalendarCallError::Fatal(AppError::Unavailable(message))
}

pub(crate) fn required_str(item: &Value, field: &str) -> Result<String, CalendarCallError> {
    item.get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty() || field != "id")
        .map(str::to_string)
        .ok_or_else(|| shape_error(format!("provider answer has no {field}")))
}

pub(crate) fn optional_str<'a>(item: &'a Value, field: &str) -> Option<&'a str> {
    item.get(field).and_then(Value::as_str)
}

/// The proxy bound to one verified account.
pub struct AccountProxy<'a> {
    client: &'a ComposioClient,
    account_id: String,
    signal: &'a CancelSignal,
    deadline: Option<Instant>,
    sent_write: AtomicBool,
}

impl<'a> AccountProxy<'a> {
    pub fn new(
        client: &'a ComposioClient,
        account_id: &str,
        signal: &'a CancelSignal,
        deadline: Option<Instant>,
    ) -> Self {
        Self {
            client,
            account_id: account_id.to_string(),
            signal,
            deadline,
            sent_write: AtomicBool::new(false),
        }
    }

    pub fn sent_write(&self) -> bool {
        self.sent_write.load(Ordering::SeqCst)
    }

    pub async fn call(&self, request: ProxyRequest) -> Result<ProxyAnswer, CalendarCallError> {
        if request.method == "POST" {
            self.sent_write.store(true, Ordering::SeqCst);
        }
        let mut body = serde_json::Map::new();
        body.insert(
            "endpoint".to_string(),
            Value::String(request.endpoint.clone()),
        );
        body.insert(
            "method".to_string(),
            Value::String(request.method.to_string()),
        );
        body.insert(
            "connected_account_id".to_string(),
            Value::String(self.account_id.clone()),
        );
        if !request.parameters.is_empty() {
            body.insert(
                "parameters".to_string(),
                Value::Array(
                    request
                        .parameters
                        .iter()
                        .map(|param| {
                            json!({
                                "in": param.in_kind,
                                "name": param.name,
                                "value": param.value,
                            })
                        })
                        .collect(),
                ),
            );
        }
        if let Some(inner) = &request.body {
            body.insert("body".to_string(), inner.clone());
        }
        let answer = self
            .client
            .request(
                reqwest::Method::POST,
                "/api/v3.1/tools/execute/proxy",
                &[],
                Some(&Value::Object(body)),
                false,
                self.signal,
                self.deadline,
            )
            .await
            .map_err(|error| {
                if is_outage(&error) {
                    CalendarCallError::Outage
                } else {
                    CalendarCallError::Fatal(AppError::Unavailable(redact_text(&error.message)))
                }
            })?;
        let status = answer
            .get("status")
            .and_then(Value::as_u64)
            .filter(|status| *status <= u16::MAX as u64)
            .map(|status| status as u16)
            .ok_or_else(|| shape_error("provider answer has no status".to_string()))?;
        Ok(ProxyAnswer {
            status,
            data: answer.get("data").cloned().unwrap_or(Value::Null),
        })
    }
}

/// P2: classify a non-2xx proxy answer.
pub fn failure(answer: &ProxyAnswer, write: bool) -> CalendarResponse {
    let code = answer.status;
    let refusal = access_refusal(&answer.data.to_string(), Some(code));
    let may_have_saved = write && (code < 400 || code == 408 || code >= 500);
    let status = if may_have_saved {
        CalendarFailureStatus::Uncertain
    } else if refusal.is_some_and(|(reason, _)| reason == "rate_limited") {
        CalendarFailureStatus::Unavailable
    } else if code == 401 || code == 403 {
        CalendarFailureStatus::Denied
    } else {
        CalendarFailureStatus::Unavailable
    };
    if refusal.is_none() && status != CalendarFailureStatus::Denied {
        return CalendarResponse::Failure(CalendarFailure {
            status,
            detail: None,
        });
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(message) = provider_message(&answer.data) {
        parts.push(message);
    }
    if let Some((_, recovery)) = refusal {
        parts.push(recovery.to_string());
    }
    let detail = parts.join(" ");
    CalendarResponse::Failure(CalendarFailure {
        status,
        detail: (!detail.is_empty()).then_some(detail),
    })
}

/// The provider's own message, cleaned and clipped to 400
/// characters with a sentence sign (P2).
fn provider_message(data: &Value) -> Option<String> {
    let raw = data.pointer("/error/message").and_then(Value::as_str)?;
    let message = redact_text(raw.trim());
    if message.is_empty() {
        return None;
    }
    let mut said: String = if message.chars().count() > 400 {
        let cut: String = message.chars().take(400).collect();
        format!("{cut}…")
    } else {
        message
    };
    let last = said.chars().last();
    if !matches!(last, Some('.' | '!' | '?' | '…')) {
        said.push('.');
    }
    Some(said)
}

pub fn okay(answer: &ProxyAnswer) -> bool {
    (200..300).contains(&answer.status)
}

/// The Composio calendar provider (A1-A3 over the proxy).
pub struct ComposioCalendars {
    client: ComposioClient,
}

impl ComposioCalendars {
    pub fn new(client: ComposioClient) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl ConnectedCalendars for ComposioCalendars {
    fn supports_calendar(&self, connection: &ConnectedAccount) -> bool {
        supports_connected_calendar(connection)
    }

    async fn calendar(
        &self,
        connection: &ConnectedAccount,
        operation: &CalendarOperation,
        write_key: &str,
        context: &AppContext,
    ) -> Result<CalendarResponse, AppError> {
        let account_id = connection
            .provider_ref
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let Some(account_id) = account_id else {
            return Ok(CalendarResponse::unavailable());
        };
        if !supports_connected_calendar(connection) {
            return Ok(CalendarResponse::unavailable());
        }
        let proxy = AccountProxy::new(
            &self.client,
            account_id,
            &context.signal,
            context.deadline,
        );
        // A1: the account must still be active for its owner.
        let owner = accounts::owner_id(&context.user_id, connection.organization_id.as_deref());
        let active = accounts::account_ids(
            &self.client,
            &owner,
            std::slice::from_ref(&connection.external_id),
            &["ACTIVE"],
            &context.signal,
            context.deadline,
        )
        .await
        .map_err(|error| {
            if is_outage(&error) {
                CalendarCallError::Outage
            } else {
                CalendarCallError::Fatal(AppError::Unavailable(redact_text(&error.message)))
            }
        });
        let result = match active {
            Err(error) => Err(error),
            Ok(ids) if !ids.iter().any(|id| id == account_id) => {
                return Ok(CalendarResponse::unavailable());
            }
            Ok(_) => run_operation(connection, operation, &proxy, write_key).await,
        };
        match result {
            Ok(response) => Ok(response),
            Err(CalendarCallError::Outage) => {
                if context.signal.is_cancelled() {
                    return Err(AppError::Unavailable("cancelled".to_string()));
                }
                tracing::warn!(
                    operation = %operation.action_name(),
                    "connected calendar operation failed"
                );
                Ok(CalendarResponse::Failure(CalendarFailure {
                    status: if proxy.sent_write() {
                        CalendarFailureStatus::Uncertain
                    } else {
                        CalendarFailureStatus::Unavailable
                    },
                    detail: None,
                }))
            }
            Err(CalendarCallError::Fatal(error)) => {
                if context.signal.is_cancelled() {
                    return Err(AppError::Unavailable("cancelled".to_string()));
                }
                Err(error)
            }
        }
    }
}

async fn run_operation(
    connection: &ConnectedAccount,
    operation: &CalendarOperation,
    proxy: &AccountProxy<'_>,
    write_key: &str,
) -> Result<CalendarResponse, CalendarCallError> {
    // A2: the calendar must be this connection's own.
    if let Some(target) = operation.target_calendar()
        && (target.source != CalendarSource::Connected
            || target.account_id != connection.connection_id)
    {
        return Ok(CalendarResponse::unavailable());
    }
    let hashed = write_key_hash(write_key);
    match accounts::slug_key(&connection.external_id).as_str() {
        "googlecalendar" => {
            super::calendar_google::google(proxy, connection, operation, &hashed).await
        }
        _ => super::calendar_outlook::outlook(proxy, connection, operation, &hashed).await,
    }
}

