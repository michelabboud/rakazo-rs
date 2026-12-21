//! Expo push transport (MSG-22): the wire format, ticket parsing,
//! back-off POSTs and receipt reads of TS `expo-push.ts` (chat sends
//! only; call pushes land with MTG-15). One POST per device, exactly
//! as TS sends them. The access token is optional: sent as a bearer
//! token whenever configured, trimmed like TS.

use std::time::Duration;

use serde_json::{Map, Value, json};

pub const EXPO_PUSH_URL: &str = "https://exp.host/--/api/v2/push/send";
pub const EXPO_RECEIPTS_URL: &str = "https://exp.host/--/api/v2/push/getReceipts";
pub const EXPO_PUSH_TIMEOUT: Duration = Duration::from_secs(15);
/// Expo suggests reading receipts 15 minutes after a send.
pub const EXPO_RECEIPT_DELAY_MS: i64 = 15 * 60_000;
/// Keeps a push well inside Expo's 4096-byte payload limit.
pub const MAX_PUSH_TITLE_CHARS: usize = 100;
pub const MAX_PUSH_BODY_CHARS: usize = 180;
pub const MAX_PUSH_PAYLOAD_BYTES: usize = 3300;
pub const MAX_EXPO_PUSH_RESPONSE_BYTES: usize = 64 * 1024;
const RESPONSE_TOO_LARGE: &str = "Expo push response is too large.";
const DEFAULT_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(1_000), Duration::from_millis(2_000)];

/// TS `capped`: Unicode-scalar cap, the last slot becomes an ellipsis.
pub fn capped(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{kept}…")
}

/// One Expo ticket (`data` entry of a send reply, or one receipt).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpoTicket {
    pub status: Option<String>,
    pub id: Option<String>,
    pub message: Option<String>,
    /// `details.error`, e.g. `DeviceNotRegistered`.
    pub error: Option<String>,
}

fn ticket_of(item: &Value) -> Option<ExpoTicket> {
    let object = item.as_object()?;
    let details_error = object
        .get("details")
        .and_then(Value::as_object)
        .and_then(|details| details.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(ExpoTicket {
        status: object
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned),
        id: object.get("id").and_then(Value::as_str).map(str::to_owned),
        message: object
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned),
        error: details_error,
    })
}

/// TS `expoPushTickets`: an array passes through, one object wraps.
pub fn expo_push_tickets(body: Option<&Value>) -> Vec<ExpoTicket> {
    let Some(data) = body.and_then(|value| value.get("data")) else {
        return Vec::new();
    };
    match data {
        Value::Array(items) => items.iter().filter_map(ticket_of).collect(),
        Value::Object(_) => ticket_of(data).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn request_error_list(body: Option<&Value>) -> Vec<(Option<String>, Option<String>)> {
    let Some(errors) = body
        .and_then(|value| value.get("errors"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    errors
        .iter()
        .map(|error| {
            let object = error.as_object();
            (
                object
                    .and_then(|o| o.get("code"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                object
                    .and_then(|o| o.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            )
        })
        .collect()
}

fn unauthorized_error(
    body: Option<&Value>,
    status: u16,
    access_token: Option<&str>,
) -> Option<String> {
    let unauthorized = status == 401
        || request_error_list(body)
            .iter()
            .any(|(code, _)| code.as_deref() == Some("UNAUTHORIZED"));
    if !unauthorized {
        return None;
    }
    Some(
        if access_token.is_some() {
            "Expo rejected EXPO_ACCESS_TOKEN; it may be revoked or belong to another project."
        } else {
            "Expo requires an access token for this project; set EXPO_ACCESS_TOKEN."
        }
        .to_owned(),
    )
}

/// TS `expoRequestError`: a whole-request failure, as opposed to one ticket.
fn request_error(body: Option<&Value>, status: u16, access_token: Option<&str>) -> Option<String> {
    if let Some(message) = unauthorized_error(body, status, access_token) {
        return Some(message);
    }
    let errors = request_error_list(body);
    if !errors.is_empty() {
        return Some(
            errors
                .iter()
                .map(|(_, message)| {
                    message
                        .clone()
                        .unwrap_or_else(|| "expo push error".to_owned())
                })
                .collect::<Vec<_>>()
                .join("; "),
        );
    }
    if !(200..300).contains(&status) {
        return Some(format!("expo push failed ({status})"));
    }
    None
}

/// TS `expoPushErrorMessage`: ticket errors unless the request itself failed.
fn push_error_message(
    body: Option<&Value>,
    status: u16,
    access_token: Option<&str>,
) -> Option<String> {
    let failed: Vec<ExpoTicket> = expo_push_tickets(body)
        .into_iter()
        .filter(|ticket| ticket.status.as_deref() == Some("error"))
        .collect();
    if request_error_list(body).is_empty() && !failed.is_empty() {
        return Some(
            failed
                .iter()
                .map(|ticket| {
                    ticket
                        .message
                        .clone()
                        .or_else(|| ticket.error.clone())
                        .unwrap_or_else(|| "expo push ticket error".to_owned())
                })
                .collect::<Vec<_>>()
                .join("; "),
        );
    }
    request_error(body, status, access_token)
}

/// TS `expoAskedToBackOff`: 429, 5xx, or a rate-limited first ticket.
fn asked_to_back_off(status: u16, body: Option<&Value>) -> bool {
    status == 429
        || status >= 500
        || expo_push_tickets(body)
            .first()
            .and_then(|ticket| ticket.error.as_deref())
            == Some("MessageRateExceeded")
}

/// What one device send decided (TS `deliverTo`'s ticket handling).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpoSend {
    Delivered { ticket_id: Option<String> },
    DeviceNotRegistered,
    Failed(String),
}

/// What a receipt read decided (TS `checkReceipt`'s branches).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptOutcome {
    /// Expo still asked for back-off after the retries: nothing read.
    BackedOff,
    /// No receipt for the ticket: Expo lost it, nothing left to check.
    Missing,
    Ticket(ExpoTicket),
}

/// The sender identity inside `data.sender` (avatar omitted, MSG-22).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushSender {
    pub bot_id: String,
    pub name: String,
}

/// TS `expoPushData`: the payload a notification tap opens the chat from.
pub fn expo_push_data(input: &ExpoDataInput) -> Value {
    let mut data = Map::new();
    data.insert("kind".to_owned(), json!(input.kind));
    if let Some(sender) = &input.sender {
        data.insert(
            "sender".to_owned(),
            json!({ "botId": sender.bot_id, "name": sender.name }),
        );
    }
    data.insert("botId".to_owned(), json!(input.bot_id));
    data.insert("threadId".to_owned(), json!(input.thread_id));
    if let Some(message_id) = &input.message_id {
        data.insert("messageId".to_owned(), json!(message_id));
    }
    if let Some(run_id) = &input.run_id {
        data.insert("runId".to_owned(), json!(run_id));
    }
    data.insert("deliveryId".to_owned(), json!(input.delivery_id));
    if !input.space_id.is_empty() {
        data.insert("spaceId".to_owned(), json!(input.space_id));
    }
    if let Some(group_id) = &input.group_id {
        data.insert("groupId".to_owned(), json!(group_id));
    }
    Value::Object(data)
}

/// Fields `expo_push_data` reads.
#[derive(Debug, Clone)]
pub struct ExpoDataInput {
    pub kind: String,
    pub sender: Option<PushSender>,
    pub bot_id: String,
    pub thread_id: String,
    pub message_id: Option<String>,
    pub run_id: Option<String>,
    pub delivery_id: String,
    pub space_id: String,
    pub group_id: Option<String>,
}

/// Fields one device payload reads (TS `deliverTo`'s `build`).
#[derive(Debug, Clone)]
pub struct ExpoMessageInput {
    pub token: String,
    pub android_sender: bool,
    pub title: String,
    pub body: String,
    pub badge: Option<i64>,
    pub thread_id: String,
    pub urgent: bool,
    pub sound: bool,
    pub has_sender: bool,
    pub data: Value,
}

/// TS `deliverTo`'s payload build: caps, then halving the body until
/// the JSON fits the push budget. Android-sender devices get a
/// data-only payload (no `tag`, or the system draws it blank).
pub fn build_message(input: &ExpoMessageInput) -> Value {
    let title = capped(&input.title, MAX_PUSH_TITLE_CHARS);
    let mut body_chars = MAX_PUSH_BODY_CHARS;
    let mut text = capped(&input.body, body_chars);
    let build = |text: &str| {
        let mut payload = Map::new();
        payload.insert("to".to_owned(), json!(input.token));
        payload.insert("collapseId".to_owned(), json!(input.thread_id));
        if let Some(badge) = input.badge {
            payload.insert("badge".to_owned(), json!(badge));
        }
        if input.android_sender {
            if input.urgent {
                payload.insert("priority".to_owned(), json!("high"));
            }
            let mut data = input.data.as_object().cloned().unwrap_or_default();
            data.insert("notificationTitle".to_owned(), json!(title));
            data.insert("notificationBody".to_owned(), json!(text));
            if input.sound {
                data.insert("notificationSound".to_owned(), json!(true));
            }
            if let Some(badge) = input.badge {
                data.insert("notificationBadge".to_owned(), json!(badge));
            }
            payload.insert("data".to_owned(), Value::Object(data));
        } else {
            payload.insert("tag".to_owned(), json!(input.thread_id));
            payload.insert("title".to_owned(), json!(title));
            payload.insert("body".to_owned(), json!(text));
            payload.insert("data".to_owned(), input.data.clone());
            if input.has_sender {
                payload.insert("mutableContent".to_owned(), json!(true));
            }
            if input.urgent {
                payload.insert("priority".to_owned(), json!("high"));
            }
            if input.sound {
                payload.insert("sound".to_owned(), json!("default"));
            }
        }
        Value::Object(payload)
    };
    let mut payload = build(&text);
    while serde_json::to_string(&payload).map_or(0, |s| s.len()) > MAX_PUSH_PAYLOAD_BYTES
        && body_chars > 1
    {
        body_chars /= 2;
        text = capped(&input.body, body_chars);
        payload = build(&text);
    }
    payload
}

/// Expo HTTP client: sends and receipt reads with TS back-off rules.
#[derive(Clone)]
pub struct ExpoClient {
    access_token: Option<String>,
    retry_delays: Vec<Duration>,
    push_url: String,
    receipts_url: String,
    http: Option<reqwest::Client>,
}

impl ExpoClient {
    /// The production client; the token is sent only when configured.
    pub fn new(access_token: Option<String>) -> Self {
        Self::with_parts(
            access_token,
            DEFAULT_RETRY_DELAYS.to_vec(),
            EXPO_PUSH_URL,
            EXPO_RECEIPTS_URL,
        )
    }

    /// Explicit parts (tests point both endpoints at a local server).
    pub fn with_parts(
        access_token: Option<String>,
        retry_delays: Vec<Duration>,
        push_url: &str,
        receipts_url: &str,
    ) -> Self {
        Self {
            access_token: access_token
                .map(|token| token.trim().to_owned())
                .filter(|token| !token.is_empty()),
            retry_delays,
            push_url: push_url.to_owned(),
            receipts_url: receipts_url.to_owned(),
            http: reqwest::Client::builder()
                .timeout(EXPO_PUSH_TIMEOUT)
                .build()
                .ok(),
        }
    }

    /// Send one device payload and read its ticket (TS `deliverTo`).
    pub async fn send_one(&self, payload: &Value) -> ExpoSend {
        let (status, body) = match self
            .post_with_backoff(&self.push_url.clone(), payload)
            .await
        {
            Ok(reply) => reply,
            Err(message) => return ExpoSend::Failed(message),
        };
        if (200..300).contains(&status) && body.is_none() {
            return ExpoSend::Failed("Expo push returned an invalid response.".to_owned());
        }
        let ticket = expo_push_tickets(body.as_ref()).into_iter().next();
        if ticket.as_ref().and_then(|t| t.error.as_deref()) == Some("DeviceNotRegistered") {
            return ExpoSend::DeviceNotRegistered;
        }
        if let Some(failure) =
            unauthorized_error(body.as_ref(), status, self.access_token.as_deref())
                .or_else(|| push_error_message(body.as_ref(), status, self.access_token.as_deref()))
        {
            return ExpoSend::Failed(failure);
        }
        ExpoSend::Delivered {
            ticket_id: ticket.and_then(|t| t.id),
        }
    }

    /// Read one ticket's receipt (TS `checkReceipt`'s fetch).
    pub async fn fetch_receipt(&self, ticket_id: &str) -> Result<ReceiptOutcome, String> {
        let payload = json!({ "ids": [ticket_id] });
        let (status, body) = self
            .post_with_backoff(&self.receipts_url.clone(), &payload)
            .await?;
        if asked_to_back_off(status, body.as_ref()) {
            tracing::warn!(
                class = "notification",
                status,
                "expo push receipt unavailable"
            );
            return Ok(ReceiptOutcome::BackedOff);
        }
        if let Some(failure) = request_error(body.as_ref(), status, self.access_token.as_deref()) {
            return Err(failure);
        }
        let receipt = body
            .as_ref()
            .and_then(|value| value.get("data"))
            .and_then(Value::as_object)
            .and_then(|data| data.get(ticket_id))
            .and_then(ticket_of);
        Ok(match receipt {
            Some(ticket) => ReceiptOutcome::Ticket(ticket),
            None => {
                tracing::warn!(class = "notification", "expo push receipt missing");
                ReceiptOutcome::Missing
            }
        })
    }

    /// TS `postWithBackoff`: retry Expo's back-off answers on the
    /// configured delays; a too-large reply fails at once.
    async fn post_with_backoff(
        &self,
        url: &str,
        payload: &Value,
    ) -> Result<(u16, Option<Value>), String> {
        for attempt in 0.. {
            let reply = self.post_once(url, payload).await;
            let retry_delay = self.retry_delays.get(attempt);
            match (reply, retry_delay) {
                (Ok((status, body)), Some(delay)) if asked_to_back_off(status, body.as_ref()) => {
                    tokio::time::sleep(*delay).await;
                }
                (Ok(reply), _) => return Ok(reply),
                (Err(message), _) => return Err(message),
            }
        }
        unreachable!()
    }

    /// TS `postToExpo`: a network failure reads as a 503 carrying the
    /// error message, so the caller retries it like one.
    async fn post_once(&self, url: &str, payload: &Value) -> Result<(u16, Option<Value>), String> {
        let Some(client) = &self.http else {
            return Ok((
                503,
                Some(
                    json!({ "errors": [{ "message": "outbound HTTP client could not be built" }] }),
                ),
            ));
        };
        let mut request = client
            .post(url)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .json(payload);
        if let Some(token) = &self.access_token {
            request = request.bearer_auth(token);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(class = "notification", error = %error, "expo push request failed");
                return Ok((
                    503,
                    Some(json!({ "errors": [{ "message": error.to_string() }] })),
                ));
            }
        };
        let status = response.status().as_u16();
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(class = "notification", error = %error, "expo push request failed");
                return Ok((
                    503,
                    Some(json!({ "errors": [{ "message": error.to_string() }] })),
                ));
            }
        };
        if bytes.len() > MAX_EXPO_PUSH_RESPONSE_BYTES {
            return Err(RESPONSE_TOO_LARGE.to_owned());
        }
        if bytes.is_empty() {
            return Ok((status, None));
        }
        let body = serde_json::from_slice::<Value>(&bytes).ok();
        Ok((status, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_input() -> ExpoDataInput {
        ExpoDataInput {
            kind: "completion".to_owned(),
            sender: Some(PushSender {
                bot_id: "bot1".to_owned(),
                name: "Helper".to_owned(),
            }),
            bot_id: "bot1".to_owned(),
            thread_id: "thread1".to_owned(),
            message_id: Some("msg1".to_owned()),
            run_id: None,
            delivery_id: "del1".to_owned(),
            space_id: "space1".to_owned(),
            group_id: Some("group1".to_owned()),
        }
    }

    fn message_input(android_sender: bool) -> ExpoMessageInput {
        ExpoMessageInput {
            token: "ExponentPushToken[x]".to_owned(),
            android_sender,
            title: "Helper".to_owned(),
            body: "hi".to_owned(),
            badge: Some(3),
            thread_id: "thread1".to_owned(),
            urgent: true,
            sound: true,
            has_sender: true,
            data: expo_push_data(&data_input()),
        }
    }

    #[test]
    fn capped_counts_scalars_and_ellipsizes() {
        assert_eq!(capped("abc", 3), "abc");
        assert_eq!(capped("abcd", 3), "ab…");
        assert_eq!(capped("héllo", 3), "hé…");
        assert_eq!(capped("", 0), "");
    }

    #[test]
    fn tickets_parse_array_or_single_object() {
        let array = json!({ "data": [{ "status": "ok", "id": "t1" }, null, { "status": "error", "details": { "error": "DeviceNotRegistered" } }] });
        let tickets = expo_push_tickets(Some(&array));
        assert_eq!(tickets.len(), 2);
        assert_eq!(tickets[0].id.as_deref(), Some("t1"));
        assert_eq!(tickets[1].error.as_deref(), Some("DeviceNotRegistered"));
        let single = json!({ "data": { "status": "ok" } });
        assert_eq!(expo_push_tickets(Some(&single)).len(), 1);
        assert_eq!(expo_push_tickets(None), Vec::new());
        assert_eq!(expo_push_tickets(Some(&json!({ "data": 5 }))), Vec::new());
    }

    #[test]
    fn send_failures_prefer_ticket_messages_then_request_errors() {
        let ticket_error = json!({ "data": [{ "status": "error", "message": "bad token" }] });
        assert_eq!(
            push_error_message(Some(&ticket_error), 200, None).as_deref(),
            Some("bad token")
        );
        let request_error = json!({ "errors": [{ "message": "nope" }] });
        assert_eq!(
            push_error_message(Some(&request_error), 200, None).as_deref(),
            Some("nope")
        );
        assert_eq!(
            push_error_message(None, 502, None).as_deref(),
            Some("expo push failed (502)")
        );
        assert_eq!(
            push_error_message(Some(&json!({ "data": [{ "status": "ok" }] })), 200, None),
            None
        );
    }

    #[test]
    fn unauthorized_names_the_token_setting() {
        assert_eq!(
            unauthorized_error(None, 401, None).as_deref(),
            Some("Expo requires an access token for this project; set EXPO_ACCESS_TOKEN.")
        );
        assert_eq!(
            unauthorized_error(None, 401, Some("tok")).as_deref(),
            Some(
                "Expo rejected EXPO_ACCESS_TOKEN; it may be revoked or belong to another project."
            )
        );
        let coded = json!({ "errors": [{ "code": "UNAUTHORIZED", "message": "x" }] });
        assert!(unauthorized_error(Some(&coded), 200, None).is_some());
        assert_eq!(unauthorized_error(None, 200, None), None);
    }

    #[test]
    fn data_omits_absent_fields() {
        let mut input = data_input();
        input.sender = None;
        input.message_id = None;
        input.space_id = String::new();
        input.group_id = None;
        let data = expo_push_data(&input);
        assert_eq!(data.get("kind").and_then(Value::as_str), Some("completion"));
        assert!(data.get("sender").is_none());
        assert!(data.get("messageId").is_none());
        assert!(data.get("spaceId").is_none());
        assert!(data.get("groupId").is_none());
        assert_eq!(data.get("deliveryId").and_then(Value::as_str), Some("del1"));
    }

    #[test]
    fn normal_message_carries_tag_title_and_sender_flags() {
        let payload = build_message(&message_input(false));
        assert_eq!(payload.get("tag").and_then(Value::as_str), Some("thread1"));
        assert_eq!(
            payload.get("collapseId").and_then(Value::as_str),
            Some("thread1")
        );
        assert_eq!(payload.get("title").and_then(Value::as_str), Some("Helper"));
        assert_eq!(payload.get("badge").and_then(Value::as_i64), Some(3));
        assert_eq!(
            payload.get("priority").and_then(Value::as_str),
            Some("high")
        );
        assert_eq!(
            payload.get("sound").and_then(Value::as_str),
            Some("default")
        );
        assert_eq!(payload.get("mutableContent"), Some(&json!(true)));
        assert_eq!(
            payload
                .get("data")
                .and_then(|d| d.get("sender"))
                .and_then(|s| s.get("botId"))
                .and_then(Value::as_str),
            Some("bot1")
        );
    }

    #[test]
    fn android_sender_message_is_data_only() {
        let payload = build_message(&message_input(true));
        assert!(payload.get("tag").is_none());
        assert!(payload.get("title").is_none());
        assert_eq!(
            payload.get("priority").and_then(Value::as_str),
            Some("high")
        );
        let data = payload.get("data").expect("data");
        assert_eq!(
            data.get("notificationTitle").and_then(Value::as_str),
            Some("Helper")
        );
        assert_eq!(
            data.get("notificationBody").and_then(Value::as_str),
            Some("hi")
        );
        assert_eq!(data.get("notificationSound"), Some(&json!(true)));
        assert_eq!(
            data.get("notificationBadge").and_then(Value::as_i64),
            Some(3)
        );
    }

    #[test]
    fn long_body_halves_until_the_payload_fits() {
        let mut input = message_input(false);
        input.body = "x".repeat(4000);
        input.data = json!({ "pad": "y".repeat(2000) });
        let payload = build_message(&input);
        let encoded = serde_json::to_string(&payload).expect("json");
        assert!(
            encoded.len() <= MAX_PUSH_PAYLOAD_BYTES,
            "payload was {} bytes",
            encoded.len()
        );
        assert!(
            payload
                .get("body")
                .and_then(Value::as_str)
                .expect("body")
                .len()
                < 4000
        );
    }

    #[test]
    fn backoff_reads_status_and_first_ticket() {
        assert!(asked_to_back_off(429, None));
        assert!(asked_to_back_off(503, None));
        let limited = json!({ "data": [{ "status": "error", "details": { "error": "MessageRateExceeded" } }] });
        assert!(asked_to_back_off(200, Some(&limited)));
        let fine = json!({ "data": [{ "status": "ok" }] });
        assert!(!asked_to_back_off(200, Some(&fine)));
    }
}
