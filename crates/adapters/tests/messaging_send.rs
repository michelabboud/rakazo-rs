//! MSG-5 acceptance cases 1–12 (plan
//! `docs/plans/muse/messaging/MSG-5-send-slack-telegram-whatsapp-sendblue.md`):
//! exact requests per platform against a recording executor (case
//! 13 adds one real loopback round-trip through the production
//! reqwest executor), the P4 permanent taxonomy with exactly one
//! request per failure, file gates and the Slack upload sequence,
//! broadcast refusals, direct-thread opening in every mode,
//! receipts/delete/link/history/channel-name rules, and the
//! no-token-in-errors sweep (case 12).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use rakazo_adapters::messaging_registry::MessagingRegistry;
use rakazo_adapters::messaging_rest::{
    MessagingMountOptions, RequestSpec, decode_sendblue_thread_id, encode_sendblue_thread_id,
};
use rakazo_adapters::messaging_send::http::{
    HttpFuture, MultipartRequest, PlatformHttp, RawRequest, RawResponse,
};
use rakazo_adapters::messaging_send::{
    PlatformSender, ReqwestPlatformHttp, SendError, SendFile, SendRequest,
};
use rakazo_core::messaging_connections::{
    MessagingConnections, MessagingConnectionsFuture, MessagingInstallationRecord,
    MessagingInstallationSummary, ProviderConfigRecord,
};

const TOKENS: [&str; 8] = [
    "SENT-SLACK-TOKEN",
    "SENT-TG-TOKEN",
    "SENT-TG-WORK-TOKEN",
    "SENT-WA-TOKEN",
    "SENT-SB-KEYID",
    "SENT-SB-SECRET",
    "SENT-INST-TOKEN",
    "SENT-LW-KEY",
];

fn assert_clean(error: &SendError) {
    for token in TOKENS {
        assert!(
            !error.message.contains(token),
            "error leaked {token}: {}",
            error.message
        );
    }
}

#[derive(Debug, Clone)]
struct Recorded {
    kind: &'static str,
    url: String,
    headers: Vec<(String, String)>,
    body: Value,
    text_fields: Vec<(String, String)>,
    file_field: String,
    file_name: String,
    file_mime: String,
    file_bytes_len: usize,
}

#[derive(Default)]
struct RecordingHttp {
    calls: Mutex<Vec<Recorded>>,
    script: Mutex<VecDeque<Result<RawResponse, String>>>,
}

impl RecordingHttp {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn push(&self, resp: Result<RawResponse, String>) {
        self.script.lock().unwrap().push_back(resp);
    }

    fn calls(&self) -> Vec<Recorded> {
        self.calls.lock().unwrap().clone()
    }

    fn next(&self) -> Result<RawResponse, String> {
        self.script.lock().unwrap().pop_front().unwrap_or_else(|| {
            Ok(RawResponse {
                status: 200,
                retry_after: None,
                body: json!({ "ok": true }),
            })
        })
    }
}

impl PlatformHttp for RecordingHttp {
    fn execute_spec<'a>(
        &'a self,
        spec: &'a RequestSpec,
        _timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        self.calls.lock().unwrap().push(Recorded {
            kind: "spec",
            url: spec.url.clone(),
            headers: spec.headers.clone(),
            body: spec.body.clone(),
            text_fields: Vec::new(),
            file_field: String::new(),
            file_name: String::new(),
            file_mime: String::new(),
            file_bytes_len: 0,
        });
        let next = self.next();
        Box::pin(async move { next })
    }

    fn execute_multipart<'a>(
        &'a self,
        request: &'a MultipartRequest,
        _timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        self.calls.lock().unwrap().push(Recorded {
            kind: "multipart",
            url: request.url.clone(),
            headers: request.headers.clone(),
            body: Value::Null,
            text_fields: request.text_fields.clone(),
            file_field: request.file_field.clone(),
            file_name: request.file_name.clone(),
            file_mime: request.file_mime.clone(),
            file_bytes_len: request.file_bytes.len(),
        });
        let next = self.next();
        Box::pin(async move { next })
    }

    fn execute_raw<'a>(
        &'a self,
        request: &'a RawRequest,
        _timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        self.calls.lock().unwrap().push(Recorded {
            kind: "raw",
            url: request.url.clone(),
            headers: request.headers.clone(),
            body: json!({ "bytes": request.body.len() }),
            text_fields: Vec::new(),
            file_field: String::new(),
            file_name: String::new(),
            file_mime: String::new(),
            file_bytes_len: request.body.len(),
        });
        let next = self.next();
        Box::pin(async move { next })
    }
}

fn resp(status: u16, body: Value) -> Result<RawResponse, String> {
    Ok(RawResponse {
        status,
        retry_after: None,
        body,
    })
}

fn resp_retry(status: u16, body: Value, secs: u64) -> Result<RawResponse, String> {
    Ok(RawResponse {
        status,
        retry_after: Some(Duration::from_secs(secs)),
        body,
    })
}

#[derive(Default)]
struct FakeStore {
    configs: Mutex<HashMap<String, (String, String)>>,
    installations: Mutex<HashMap<String, MessagingInstallationRecord>>,
}

impl FakeStore {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn set_config(&self, provider: &str, marker: &str, plaintext: &str) {
        self.configs.lock().unwrap().insert(
            provider.to_owned(),
            (marker.to_owned(), plaintext.to_owned()),
        );
    }

    fn add_installation(&self, record: MessagingInstallationRecord) {
        self.installations
            .lock()
            .unwrap()
            .insert(record.id.clone(), record);
    }
}

impl MessagingConnections for FakeStore {
    fn provider_config<'a>(
        &'a self,
        provider: &'a str,
    ) -> MessagingConnectionsFuture<'a, Option<ProviderConfigRecord>> {
        Box::pin(async move {
            Ok(self
                .configs
                .lock()
                .unwrap()
                .get(provider)
                .map(|(marker, plaintext)| ProviderConfigRecord {
                    plaintext: plaintext.clone(),
                    ciphertext_digest: format!("digest:{marker}"),
                }))
        })
    }

    fn installation_by_id<'a>(
        &'a self,
        id: &'a str,
        provider: &'a str,
        space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>> {
        Box::pin(async move {
            let found = self.installations.lock().unwrap().get(id).cloned();
            Ok(match found {
                Some(r) if r.provider == provider && space_id.is_none_or(|s| s == r.space_id) => {
                    Some(r)
                }
                _ => None,
            })
        })
    }

    fn installation_by_workspace<'a>(
        &'a self,
        provider: &'a str,
        workspace_id: &'a str,
        space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>> {
        Box::pin(async move {
            let found = self
                .installations
                .lock()
                .unwrap()
                .values()
                .find(|r| r.workspace_id == workspace_id)
                .cloned();
            Ok(match found {
                Some(r) if r.provider == provider && space_id.is_none_or(|s| s == r.space_id) => {
                    Some(r)
                }
                _ => None,
            })
        })
    }

    fn installations<'a>(
        &'a self,
        provider: &'a str,
    ) -> MessagingConnectionsFuture<'a, Vec<MessagingInstallationSummary>> {
        Box::pin(async move {
            Ok(self
                .installations
                .lock()
                .unwrap()
                .values()
                .filter(|r| r.provider == provider)
                .map(|r| MessagingInstallationSummary {
                    id: r.id.clone(),
                    provider: r.provider.clone(),
                    workspace_id: r.workspace_id.clone(),
                    workspace_name: r.workspace_name.clone(),
                    space_id: r.space_id.clone(),
                    user_id: r.user_id.clone(),
                    bot_id: r.bot_id.clone(),
                })
                .collect())
        })
    }
}

fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn slack_env() -> BTreeMap<String, String> {
    env_map(&[
        ("SLACK_BOT_TOKEN", "SENT-SLACK-TOKEN"),
        ("SLACK_SIGNING_SECRET", "slack-signing"),
    ])
}

fn telegram_env() -> BTreeMap<String, String> {
    env_map(&[
        ("TELEGRAM_BOT_TOKEN", "SENT-TG-TOKEN"),
        ("TELEGRAM_WEBHOOK_SECRET_TOKEN", "tg-secret"),
        ("TELEGRAM_BOT_TOKEN_WORK", "SENT-TG-WORK-TOKEN"),
        ("TELEGRAM_WEBHOOK_SECRET_TOKEN_WORK", "tg-work-secret"),
    ])
}

fn whatsapp_env() -> BTreeMap<String, String> {
    env_map(&[
        ("WHATSAPP_ACCESS_TOKEN", "SENT-WA-TOKEN"),
        ("WHATSAPP_APP_SECRET", "wa-secret"),
        ("WHATSAPP_VERIFY_TOKEN", "wa-verify"),
        ("WHATSAPP_PHONE_NUMBER_ID", "pn-1"),
    ])
}

fn sendblue_env() -> BTreeMap<String, String> {
    env_map(&[
        ("SENDBLUE_API_KEY_ID", "SENT-SB-KEYID"),
        ("SENDBLUE_API_SECRET", "SENT-SB-SECRET"),
        ("SENDBLUE_SIGNING_SECRET", "sb-signing"),
        ("SENDBLUE_PHONE_NUMBER", "+15550001111"),
    ])
}

fn workspace_env() -> BTreeMap<String, String> {
    env_map(&[
        ("SLACK_CLIENT_ID", "cid"),
        ("SLACK_CLIENT_SECRET", "csecret"),
        ("SLACK_SIGNING_SECRET", "ws-signing"),
        ("API_URL", "https://api.example.test"),
    ])
}

fn fake_installation() -> MessagingInstallationRecord {
    MessagingInstallationRecord {
        id: "i1".into(),
        provider: "slack".into(),
        workspace_id: "T1".into(),
        workspace_name: "Workspace".into(),
        space_id: "space-1".into(),
        user_id: "user-1".into(),
        bot_id: "bot-1".into(),
        credential: "SENT-INST-TOKEN".into(),
        ciphertext_digest: "digest:i1".into(),
    }
}

fn make_sender(
    source: &BTreeMap<String, String>,
    store: Arc<FakeStore>,
    http: Arc<RecordingHttp>,
) -> PlatformSender {
    let registry = Arc::new(
        MessagingRegistry::new(
            source,
            MessagingMountOptions::default(),
            store as Arc<dyn MessagingConnections>,
        )
        .unwrap(),
    );
    PlatformSender::new(registry, http)
}

fn send<'a>(thread_id: &'a str, body: &'a str) -> SendRequest<'a> {
    SendRequest {
        thread_id,
        body,
        address: None,
        file: None,
        broadcast: false,
        space_id: None,
        idempotency_key: None,
    }
}

#[tokio::test]
async fn text_requests_are_exact_per_platform() {
    // Slack: channel only, then threaded.
    let http = RecordingHttp::new();
    http.push(resp(200, json!({ "ok": true, "ts": "1717.0002" })));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    let sent = sender.send(&send("slack:C1", "hello")).await.unwrap();
    assert_eq!(sent.handle, "1717.0002");
    let calls = http.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].url, "https://slack.com/api/chat.postMessage");
    assert!(calls[0]
        .headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer SENT-SLACK-TOKEN"));
    assert_eq!(
        calls[0].body,
        json!({ "channel": "C1", "markdown_text": "hello" })
    );

    http.push(resp(200, json!({ "ok": true, "ts": "1717.0009" })));
    sender
        .send(&send("slack:C1:1717.0001", "threaded"))
        .await
        .unwrap();
    let calls = http.calls();
    assert_eq!(
        calls[1].body,
        json!({ "channel": "C1", "markdown_text": "threaded", "thread_ts": "1717.0001" })
    );

    // Telegram: named bot token, negative chat id, topic part.
    let http = RecordingHttp::new();
    http.push(resp(
        200,
        json!({ "ok": true, "result": { "message_id": 55 } }),
    ));
    let sender = make_sender(&telegram_env(), FakeStore::new(), http.clone());
    let sent = sender
        .send(&send("telegram-work:42:7", "hi bot"))
        .await
        .unwrap();
    assert_eq!(sent.handle, "55");
    let calls = http.calls();
    assert_eq!(
        calls[0].url,
        "https://api.telegram.org/botSENT-TG-WORK-TOKEN/sendMessage"
    );
    assert_eq!(
        calls[0].body,
        json!({ "chat_id": "42", "text": "hi bot", "parse_mode": "MarkdownV2", "message_thread_id": 7 })
    );

    http.push(resp(
        200,
        json!({ "ok": true, "result": { "message_id": 56 } }),
    ));
    sender
        .send(&send("telegram:-100123", "group"))
        .await
        .unwrap();
    let calls = http.calls();
    assert_eq!(
        calls[1].url,
        "https://api.telegram.org/botSENT-TG-TOKEN/sendMessage"
    );
    assert_eq!(
        calls[1].body,
        json!({ "chat_id": "-100123", "text": "group", "parse_mode": "MarkdownV2" })
    );

    // WhatsApp: thread carries phoneNumberId:userWaId.
    let http = RecordingHttp::new();
    http.push(resp(200, json!({ "messages": [{ "id": "wamid.1" }] })));
    let sender = make_sender(&whatsapp_env(), FakeStore::new(), http.clone());
    let sent = sender
        .send(&send("whatsapp:pn-1:15551234567", "wa hi"))
        .await
        .unwrap();
    assert_eq!(sent.handle, "wamid.1");
    let calls = http.calls();
    assert_eq!(
        calls[0].url,
        "https://graph.facebook.com/v21.0/pn-1/messages"
    );
    assert_eq!(
        calls[0].body,
        json!({
            "messaging_product": "whatsapp",
            "to": "15551234567",
            "type": "text",
            "text": { "body": "wa hi" },
        })
    );

    // Sendblue DM and group, transport reported.
    let http = RecordingHttp::new();
    http.push(resp(
        200,
        json!({ "message_handle": "sb-1", "service": "iMessage" }),
    ));
    let sender = make_sender(&sendblue_env(), FakeStore::new(), http.clone());
    let dm = encode_sendblue_thread_id("+15550001111", Some("+15559998888"), None);
    let sent = sender.send(&send(&dm, "blue hi")).await.unwrap();
    assert_eq!(sent.handle, "sb-1");
    assert_eq!(sent.transport.as_deref(), Some("iMessage"));
    let calls = http.calls();
    assert_eq!(calls[0].url, "https://api.sendblue.com/api/send-message");
    assert!(
        calls[0]
            .headers
            .iter()
            .any(|(k, v)| k == "sb-api-key-id" && v == "SENT-SB-KEYID")
    );
    assert_eq!(
        calls[0].body,
        json!({ "number": "+15559998888", "content": "blue hi", "from_number": "+15550001111" })
    );

    http.push(resp(
        200,
        json!({ "message_handle": "sb-2", "service": "SMS" }),
    ));
    let group = encode_sendblue_thread_id("+15550001111", None, Some("grp-1"));
    sender.send(&send(&group, "group hi")).await.unwrap();
    let calls = http.calls();
    assert_eq!(
        calls[1].url,
        "https://api.sendblue.com/api/send-group-message"
    );
    assert_eq!(
        calls[1].body,
        json!({ "group_id": "grp-1", "content": "group hi" })
    );
}

#[tokio::test]
async fn slack_workspace_thread_resolution_and_refusals() {
    let store = FakeStore::new();
    store.add_installation(fake_installation());
    let http = RecordingHttp::new();
    http.push(resp(200, json!({ "ok": true, "ts": "1717.0003" })));
    let sender = make_sender(&workspace_env(), store.clone(), http.clone());

    let mut req = send("slack~i1:C1:1717.0001", "workspace hi");
    req.space_id = Some("space-1");
    sender.send(&req).await.unwrap();
    let calls = http.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer SENT-INST-TOKEN")
    );
    assert_eq!(calls[0].body["channel"], json!("C1"));
    assert_eq!(calls[0].body["thread_ts"], json!("1717.0001"));

    // Wrong space and removed installation: permanent, no request.
    let mut req = send("slack~i1:C1", "nope");
    req.space_id = Some("space-2");
    let err = sender.send(&req).await.unwrap_err();
    assert!(err.permanent);
    assert_eq!(err.message, "Messaging workspace unavailable");
    assert_clean(&err);

    let bare = make_sender(&workspace_env(), FakeStore::new(), http.clone());
    let err = bare.send(&send("slack~i1:C1", "nope")).await.unwrap_err();
    assert!(err.permanent);
    assert_eq!(err.message, "Messaging workspace unavailable");

    assert_eq!(http.calls().len(), 1, "refusals must not reach the wire");
}

#[tokio::test]
async fn permanent_taxonomy_one_request_each() {
    // Slack envelope codes.
    for (code, permanent) in [
        ("channel_not_found", true),
        ("not_in_channel", true),
        ("is_archived", true),
        ("invalid_auth", true),
        ("account_inactive", true),
        ("token_revoked", true),
        ("cant_delete_message", true),
        ("invalid_arguments", false),
    ] {
        let http = RecordingHttp::new();
        http.push(resp(200, json!({ "ok": false, "error": code })));
        let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
        let err = sender.send(&send("slack:C1", "x")).await.unwrap_err();
        assert_eq!(err.permanent, permanent, "slack {code}");
        assert_clean(&err);
        assert_eq!(http.calls().len(), 1, "slack {code} request count");
    }

    // Slack rate limit honors the wait, capped.
    let http = RecordingHttp::new();
    http.push(resp_retry(
        429,
        json!({ "ok": false, "error": "rate_limited" }),
        2,
    ));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    let err = sender.send(&send("slack:C1", "x")).await.unwrap_err();
    assert!(!err.permanent);
    assert_eq!(err.retry_after_ms, Some(2000));

    let http = RecordingHttp::new();
    http.push(resp_retry(429, json!({}), 999_999));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    let err = sender.send(&send("slack:C1", "x")).await.unwrap_err();
    assert_eq!(err.retry_after_ms, Some(300_000), "absurd wait capped");

    // Slack 500 and dropped connection retry.
    let http = RecordingHttp::new();
    http.push(resp(500, json!({})));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    let err = sender.send(&send("slack:C1", "x")).await.unwrap_err();
    assert!(!err.permanent);
    assert_eq!(http.calls().len(), 1);

    let http = RecordingHttp::new();
    http.push(Err("connection dropped".to_owned()));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    let err = sender.send(&send("slack:C1", "x")).await.unwrap_err();
    assert!(!err.permanent);
    assert_eq!(err.message, "provider request failed");
    assert_clean(&err);
    assert_eq!(http.calls().len(), 1);

    // Telegram: 403 permanent, 400 retries, body retry_after honored.
    let http = RecordingHttp::new();
    http.push(resp(403, json!({ "ok": false, "error_code": 403 })));
    let sender = make_sender(&telegram_env(), FakeStore::new(), http.clone());
    let err = sender.send(&send("telegram:42", "x")).await.unwrap_err();
    assert!(err.permanent, "telegram 403 permanent");
    assert_clean(&err);
    assert_eq!(http.calls().len(), 1);

    let http = RecordingHttp::new();
    http.push(resp(400, json!({ "ok": false, "error_code": 400 })));
    let sender = make_sender(&telegram_env(), FakeStore::new(), http.clone());
    let err = sender.send(&send("telegram:42", "x")).await.unwrap_err();
    assert!(!err.permanent, "telegram 400 retries (TS taxonomy)");
    assert_eq!(http.calls().len(), 1);

    let http = RecordingHttp::new();
    http.push(resp(
        429,
        json!({ "ok": false, "parameters": { "retry_after": 3 } }),
    ));
    let sender = make_sender(&telegram_env(), FakeStore::new(), http.clone());
    let err = sender.send(&send("telegram:42", "x")).await.unwrap_err();
    assert_eq!(err.retry_after_ms, Some(3000));

    let http = RecordingHttp::new();
    http.push(resp(
        429,
        json!({ "ok": false, "parameters": { "retry_after": 999_999 } }),
    ));
    let sender = make_sender(&telegram_env(), FakeStore::new(), http.clone());
    let err = sender.send(&send("telegram:42", "x")).await.unwrap_err();
    assert_eq!(err.retry_after_ms, Some(300_000));

    // WhatsApp: 131047 permanent, other codes retry.
    let http = RecordingHttp::new();
    http.push(resp(
        400,
        json!({ "error": { "code": 131047, "message": "re-engagement required" } }),
    ));
    let sender = make_sender(&whatsapp_env(), FakeStore::new(), http.clone());
    let err = sender
        .send(&send("whatsapp:pn-1:15551234567", "x"))
        .await
        .unwrap_err();
    assert!(err.permanent, "whatsapp 131047 permanent");
    assert_clean(&err);
    assert_eq!(http.calls().len(), 1);

    let http = RecordingHttp::new();
    http.push(resp(400, json!({ "error": { "code": 999 } })));
    let sender = make_sender(&whatsapp_env(), FakeStore::new(), http.clone());
    let err = sender
        .send(&send("whatsapp:pn-1:15551234567", "x"))
        .await
        .unwrap_err();
    assert!(!err.permanent);

    // Sendblue: nothing is permanent.
    let http = RecordingHttp::new();
    http.push(resp(401, json!({ "error": "bad key" })));
    let sender = make_sender(&sendblue_env(), FakeStore::new(), http.clone());
    let dm = encode_sendblue_thread_id("+15550001111", Some("+15559998888"), None);
    let err = sender.send(&send(&dm, "x")).await.unwrap_err();
    assert!(!err.permanent, "sendblue has no permanent class");
    assert_clean(&err);
    assert_eq!(http.calls().len(), 1);
}

/// MSG-25 F14: a MarkdownV2 parse rejection resends the
/// same part once as plain text; any other 400 does not.
#[tokio::test]
async fn telegram_markdown_parse_error_resends_plain_once() {
    let http = RecordingHttp::new();
    http.push(resp(
        400,
        json!({ "ok": false, "error_code": 400, "description": "Bad Request: can't parse entities: Character '*' is reserved" }),
    ));
    http.push(resp(
        200,
        json!({ "ok": true, "result": { "message_id": 99 } }),
    ));
    let sender = make_sender(&telegram_env(), FakeStore::new(), http.clone());
    let sent = sender
        .send(&send("telegram:42", "**hi** [x](https://e.com)"))
        .await
        .unwrap();
    assert_eq!(sent.handle, "99");
    let calls = http.calls();
    assert_eq!(calls.len(), 2, "parse rejection resends once");
    assert_eq!(
        calls[0].body,
        json!({ "chat_id": "42", "text": "*hi* [x](https://e.com)", "parse_mode": "MarkdownV2" })
    );
    assert_eq!(
        calls[1].body,
        json!({ "chat_id": "42", "text": "hi x (https://e.com)" })
    );

    // Caption path: the same fallback without parse_mode.
    let http = RecordingHttp::new();
    http.push(resp(
        400,
        json!({ "ok": false, "error_code": 400, "description": "Bad Request: can't parse caption entities: x" }),
    ));
    http.push(resp(
        200,
        json!({ "ok": true, "result": { "message_id": 100 } }),
    ));
    let sender = make_sender(&telegram_env(), FakeStore::new(), http.clone());
    let file = SendFile {
        name: "pic.png".into(),
        mime_type: "image/png".into(),
        data: vec![7u8; 10],
    };
    let sent = sender
        .send(&file_req("telegram:42", "**look**", &file))
        .await
        .unwrap();
    assert_eq!(sent.handle, "100");
    let calls = http.calls();
    assert_eq!(calls.len(), 2, "caption parse rejection resends once");
    assert!(
        calls[0]
            .text_fields
            .iter()
            .any(|(k, v)| k == "parse_mode" && v == "MarkdownV2")
    );
    assert!(
        calls[0]
            .text_fields
            .iter()
            .any(|(k, v)| k == "caption" && v == "*look*")
    );
    assert!(!calls[1].text_fields.iter().any(|(k, _)| k == "parse_mode"));
    assert!(
        calls[1]
            .text_fields
            .iter()
            .any(|(k, v)| k == "caption" && v == "look")
    );
}

fn file_req<'a>(thread_id: &'a str, body: &'a str, file: &'a SendFile) -> SendRequest<'a> {
    SendRequest {
        thread_id,
        body,
        address: None,
        file: Some(file),
        broadcast: false,
        space_id: None,
        idempotency_key: None,
    }
}

#[tokio::test]
async fn telegram_photo_document_and_size_gate() {
    let http = RecordingHttp::new();
    let sender = make_sender(&telegram_env(), FakeStore::new(), http.clone());

    // Photo at exactly the limit, with the row text as caption.
    http.push(resp(
        200,
        json!({ "ok": true, "result": { "message_id": 77 } }),
    ));
    let photo = SendFile {
        name: "pic.png".into(),
        mime_type: "image/png".into(),
        data: vec![7u8; 10_000_000],
    };
    let sent = sender
        .send(&file_req("telegram:42", "look", &photo))
        .await
        .unwrap();
    assert_eq!(sent.handle, "77");
    let calls = http.calls();
    assert_eq!(calls[0].kind, "multipart");
    assert!(calls[0].url.ends_with("/sendPhoto"), "{}", calls[0].url);
    assert_eq!(calls[0].file_field, "photo");
    assert_eq!(calls[0].file_name, "pic.png");
    assert_eq!(calls[0].file_mime, "image/png");
    assert_eq!(calls[0].file_bytes_len, 10_000_000);
    assert!(
        calls[0]
            .text_fields
            .iter()
            .any(|(k, v)| k == "caption" && v == "look")
    );

    // One byte over the photo limit rides as a document.
    http.push(resp(
        200,
        json!({ "ok": true, "result": { "message_id": 78 } }),
    ));
    let big_photo = SendFile {
        name: "pic.png".into(),
        mime_type: "image/png".into(),
        data: vec![7u8; 10_000_001],
    };
    sender
        .send(&file_req("telegram:42", "", &big_photo))
        .await
        .unwrap();
    let calls = http.calls();
    assert!(calls[1].url.ends_with("/sendDocument"), "{}", calls[1].url);
    assert_eq!(calls[1].file_field, "document");

    // Over the 50 MB platform limit: permanent, no request.
    let huge = SendFile {
        name: "huge.bin".into(),
        mime_type: "application/octet-stream".into(),
        data: vec![0u8; 50_000_001],
    };
    let before = http.calls().len();
    let err = sender
        .send(&file_req("telegram:42", "", &huge))
        .await
        .unwrap_err();
    assert!(err.permanent);
    assert_eq!(err.message, "File is larger than the platform accepts");
    assert_eq!(http.calls().len(), before, "oversize file reached the wire");
}

#[tokio::test]
async fn slack_upload_three_steps_and_mid_failure() {
    let http = RecordingHttp::new();
    http.push(resp(
        200,
        json!({ "ok": true, "upload_url": "https://files.slack.com/upload/abc", "file_id": "F1" }),
    ));
    http.push(resp(200, json!({})));
    http.push(resp(200, json!({ "ok": true, "files": [{ "id": "F1" }] })));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    let file = SendFile {
        name: "résumé.pdf".into(),
        mime_type: "application/pdf".into(),
        data: vec![1, 2, 3],
    };
    let sent = sender
        .send(&file_req("slack:C1:1717.0001", "", &file))
        .await
        .unwrap();
    assert_eq!(sent.handle, "F1");
    let calls = http.calls();
    assert_eq!(calls.len(), 3, "upload is three requests in order");
    assert!(
        calls[0].url.ends_with("/files.getUploadURLExternal"),
        "{}",
        calls[0].url
    );
    assert_eq!(calls[0].body["filename"], json!("résumé.pdf"));
    assert_eq!(calls[0].body["length"], json!(3));
    assert_eq!(calls[1].kind, "raw");
    assert_eq!(calls[1].url, "https://files.slack.com/upload/abc");
    assert!(
        calls[2].url.ends_with("/files.completeUploadExternal"),
        "{}",
        calls[2].url
    );
    assert_eq!(calls[2].body["channel_id"], json!("C1"));
    assert_eq!(calls[2].body["thread_ts"], json!("1717.0001"));

    // Second step failing: retryable, nothing completed or posted.
    let http = RecordingHttp::new();
    http.push(resp(
        200,
        json!({ "ok": true, "upload_url": "https://files.slack.com/upload/abc", "file_id": "F1" }),
    ));
    http.push(resp(500, json!({})));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    let err = sender
        .send(&file_req("slack:C1", "", &file))
        .await
        .unwrap_err();
    assert!(!err.permanent);
    assert_eq!(http.calls().len(), 2, "complete must not be called");

    // A hostile upload host is refused before the byte POST.
    let http = RecordingHttp::new();
    http.push(resp(
        200,
        json!({ "ok": true, "upload_url": "https://evil.example.com/steal", "file_id": "F1" }),
    ));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    let err = sender
        .send(&file_req("slack:C1", "", &file))
        .await
        .unwrap_err();
    assert!(!err.permanent);
    assert_clean(&err);
    assert_eq!(http.calls().len(), 1, "hostile upload URL reached the wire");
}

#[tokio::test]
async fn broadcast_rules() {
    let http = RecordingHttp::new();
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());

    // No thread timestamp: permanent, no request.
    let mut req = send("slack:C1", "x");
    req.broadcast = true;
    let err = sender.send(&req).await.unwrap_err();
    assert!(err.permanent);
    assert_eq!(err.message, "Only a thread reply can be broadcast");

    // With a file: permanent attachment refusal first.
    let file = SendFile {
        name: "a.txt".into(),
        mime_type: "text/plain".into(),
        data: vec![1],
    };
    let mut req = file_req("slack:C1:1717.0001", "x", &file);
    req.broadcast = true;
    let err = sender.send(&req).await.unwrap_err();
    assert_eq!(
        err.message,
        "Broadcast replies do not support file attachments"
    );

    // Threaded broadcast rides reply_broadcast.
    http.push(resp(200, json!({ "ok": true, "ts": "1717.0005" })));
    let mut req = send("slack:C1:1717.0001", "seen all");
    req.broadcast = true;
    sender.send(&req).await.unwrap();
    let calls = http.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body["reply_broadcast"], json!(true));

    // Telegram cannot broadcast.
    let tg_http = RecordingHttp::new();
    let tg = make_sender(&telegram_env(), FakeStore::new(), tg_http.clone());
    let mut req = send("telegram:42", "x");
    req.broadcast = true;
    let err = tg.send(&req).await.unwrap_err();
    assert!(err.permanent);
    assert_eq!(
        err.message,
        "Platform does not support broadcasting thread replies"
    );
    assert!(tg_http.calls().is_empty());
}

#[tokio::test]
async fn open_direct_thread_every_mode() {
    // Slack env mount: conversations.open.
    let http = RecordingHttp::new();
    http.push(resp(200, json!({ "ok": true, "channel": { "id": "D1" } })));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    let thread = sender
        .open_direct_thread("slack", "U1", None)
        .await
        .unwrap();
    assert_eq!(thread, "slack:D1");
    assert_eq!(http.calls()[0].body, json!({ "users": "U1" }));

    // Workspace: address carries the workspace, stored id is scoped,
    // and sending to it makes no further open call.
    let store = FakeStore::new();
    store.add_installation(fake_installation());
    let http = RecordingHttp::new();
    http.push(resp(200, json!({ "ok": true, "channel": { "id": "D9" } })));
    let sender = make_sender(&workspace_env(), store, http.clone());
    let thread = sender
        .open_direct_thread("slack", "T1:U1", Some("space-1"))
        .await
        .unwrap();
    assert_eq!(thread, "slack~i1:D9");
    assert!(
        http.calls()[0]
            .headers
            .iter()
            .any(|(_, v)| v == "Bearer SENT-INST-TOKEN")
    );

    http.push(resp(200, json!({ "ok": true, "ts": "1717.0010" })));
    let mut req = send(&thread, "dm hi");
    req.space_id = Some("space-1");
    sender.send(&req).await.unwrap();
    let calls = http.calls();
    assert_eq!(calls.len(), 2, "send to stored id must not re-open");
    assert!(calls[1].url.ends_with("/chat.postMessage"));

    // Unscoped address in workspace mode refuses permanently.
    let err = sender
        .open_direct_thread("slack", "U1", None)
        .await
        .unwrap_err();
    assert!(err.permanent);
    assert_eq!(err.message, "Workspace-scoped messaging address required");
    assert_clean(&err);

    // Telegram (named), WhatsApp and Sendblue construct ids offline.
    let http = RecordingHttp::new();
    let tg = make_sender(&telegram_env(), FakeStore::new(), http.clone());
    assert_eq!(
        tg.open_direct_thread("telegram-work", "4242", None)
            .await
            .unwrap(),
        "telegram-work:4242"
    );
    let wa = make_sender(&whatsapp_env(), FakeStore::new(), http.clone());
    assert_eq!(
        wa.open_direct_thread("whatsapp", "15551234567", None)
            .await
            .unwrap(),
        "whatsapp:pn-1:15551234567"
    );
    let sb = make_sender(&sendblue_env(), FakeStore::new(), http.clone());
    let thread = sb
        .open_direct_thread("sendblue", "+15559998888", None)
        .await
        .unwrap();
    let decoded = decode_sendblue_thread_id(&thread).unwrap();
    assert_eq!(decoded.contact_number.as_deref(), Some("+15559998888"));
    assert!(http.calls().is_empty(), "offline opens made requests");
}

#[tokio::test]
async fn receipts_delete_and_link_rules() {
    // Slack reaction receipt; already_reacted counts as done.
    let http = RecordingHttp::new();
    http.push(resp(200, json!({ "ok": true })));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    sender.acknowledge("slack:C1", "1717.0001", None).await;
    let calls = http.calls();
    assert!(calls[0].url.ends_with("/reactions.add"), "{}", calls[0].url);
    assert_eq!(calls[0].body["name"], json!("eyes"));
    assert_eq!(calls[0].body["timestamp"], json!("1717.0001"));

    http.push(resp(
        200,
        json!({ "ok": false, "error": "already_reacted" }),
    ));
    sender.acknowledge("slack:C1", "1717.0001", None).await;

    // Telegram's TS receipt capability is null: acknowledge is a
    // no-op there (the surface gates on it before any request).
    let http = RecordingHttp::new();
    let tg = make_sender(&telegram_env(), FakeStore::new(), http.clone());
    tg.acknowledge("telegram:42", "9", None).await;
    assert!(
        http.calls().is_empty(),
        "telegram receipt null must not call"
    );

    // Sendblue typing on a DM; none on a group.
    let http = RecordingHttp::new();
    http.push(resp(200, json!({})));
    let sb = make_sender(&sendblue_env(), FakeStore::new(), http.clone());
    let dm = encode_sendblue_thread_id("+15550001111", Some("+15559998888"), None);
    sb.acknowledge(&dm, "h1", None).await;
    let calls = http.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].url.ends_with("/api/send-typing-indicator"),
        "{}",
        calls[0].url
    );
    assert_eq!(calls[0].body["number"], json!("+15559998888"));
    let group = encode_sendblue_thread_id("+15550001111", None, Some("grp-1"));
    sb.acknowledge(&group, "h1", None).await;
    assert_eq!(http.calls().len(), 1, "group typing made a request");

    // Delete: happy path, gone message, malformed id, other platform.
    let http = RecordingHttp::new();
    http.push(resp(200, json!({ "ok": true })));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    assert!(
        sender
            .delete_message("slack:C1", "1717.0001", None)
            .await
            .unwrap()
    );
    http.push(resp(
        200,
        json!({ "ok": false, "error": "message_not_found" }),
    ));
    assert!(
        sender
            .delete_message("slack:C1", "1717.0001", None)
            .await
            .unwrap()
    );
    let before = http.calls().len();
    let err = sender
        .delete_message("slack:C1", "ephemeral:xyz", None)
        .await
        .unwrap_err();
    assert!(err.permanent);
    assert_eq!(err.message, "Invalid Slack message timestamp");
    assert_eq!(http.calls().len(), before, "malformed ts reached the wire");

    let tg_http = RecordingHttp::new();
    let tg = make_sender(&telegram_env(), FakeStore::new(), tg_http.clone());
    assert!(!tg.delete_message("telegram:42", "9", None).await.unwrap());
    assert!(tg_http.calls().is_empty());

    // Link: https only, gone messages none, malformed none.
    let http = RecordingHttp::new();
    http.push(resp(
        200,
        json!({ "ok": true, "permalink": "https://acme.slack.com/archives/C1/p17170001" }),
    ));
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());
    assert_eq!(
        sender
            .message_link("slack:C1", "1717.0001", None)
            .await
            .unwrap()
            .as_deref(),
        Some("https://acme.slack.com/archives/C1/p17170001")
    );
    http.push(resp(
        200,
        json!({ "ok": true, "permalink": "http://insecure.example/x" }),
    ));
    assert_eq!(
        sender
            .message_link("slack:C1", "1717.0001", None)
            .await
            .unwrap(),
        None,
        "non-https permalink must not be returned"
    );
    http.push(resp(
        200,
        json!({ "ok": false, "error": "thread_not_found" }),
    ));
    assert_eq!(
        sender
            .message_link("slack:C1", "1717.0001", None)
            .await
            .unwrap(),
        None
    );
    let before = http.calls().len();
    assert_eq!(
        sender
            .message_link("slack:C1", "bogus", None)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        http.calls().len(),
        before,
        "malformed handle made a request"
    );

    // Foreign workspace handle prefix refused (P14).
    let store = FakeStore::new();
    store.add_installation(fake_installation());
    let sender = make_sender(&workspace_env(), store, RecordingHttp::new());
    let err = sender
        .message_link("slack~i1:C1", "TOTHER:1717.0001", Some("space-1"))
        .await
        .unwrap_err();
    assert!(err.permanent);
    assert_eq!(err.message, "Messaging handle belongs to another workspace");
    assert_clean(&err);
}

#[tokio::test]
async fn history_ordering_rules() {
    let page = |req_limit: usize| {
        assert_eq!(req_limit, 11, "history asks limit+1");
        resp(
            200,
            json!({
                "ok": true,
                "messages": [
                    { "ts": "300.003", "user": "U3", "text": "third" },
                    { "ts": "200.002", "user": "U2", "text": "second" },
                    { "ts": "100.001", "user": "U1", "text": "first" },
                ],
            }),
        )
    };
    let http = RecordingHttp::new();
    let sender = make_sender(&slack_env(), FakeStore::new(), http.clone());

    http.push(page(11));
    let history = sender
        .fetch_history("slack:C1", "300.003", 10, None)
        .await
        .unwrap();
    let handles: Vec<&str> = history.iter().map(|m| m.handle.as_str()).collect();
    assert_eq!(
        handles,
        ["100.001", "200.002"],
        "oldest first, before excluded"
    );
    assert_eq!(history[0].body, "first");
    assert_eq!(history[0].sent_at_ms, Some(100_000));
    let calls = http.calls();
    assert_eq!(calls[0].body["limit"], json!(11));

    http.push(page(11));
    let history = sender
        .fetch_history("slack:C1", "200.002", 10, None)
        .await
        .unwrap();
    let handles: Vec<&str> = history.iter().map(|m| m.handle.as_str()).collect();
    assert_eq!(handles, ["100.001"]);

    http.push(page(11));
    let history = sender
        .fetch_history("slack:C1", "300.003", 1, None)
        .await
        .unwrap();
    let handles: Vec<&str> = history.iter().map(|m| m.handle.as_str()).collect();
    assert_eq!(handles, ["200.002"], "limit keeps the last ones before");

    http.push(page(11));
    let history = sender
        .fetch_history("slack:C1", "999.999", 10, None)
        .await
        .unwrap();
    assert!(history.is_empty(), "given message absent -> nothing");

    // Non-Slack answers empty without a request.
    let tg_http = RecordingHttp::new();
    let tg = make_sender(&telegram_env(), FakeStore::new(), tg_http.clone());
    assert!(
        tg.fetch_history("telegram:42", "9", 10, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(tg_http.calls().is_empty());
}

#[tokio::test]
async fn slack_channel_name_cache_with_test_clock() {
    let base = Instant::now();
    let offset = Arc::new(Mutex::new(Duration::ZERO));
    let clock = {
        let offset = offset.clone();
        move || base + *offset.lock().unwrap()
    };
    let http = RecordingHttp::new();
    http.push(resp(
        200,
        json!({ "ok": true, "channel": { "name": "general", "is_dm": false } }),
    ));
    let sender =
        make_sender(&slack_env(), FakeStore::new(), http.clone()).with_clock(Arc::new(clock));

    let name = sender.slack_channel_name("slack:C1", None).await.unwrap();
    assert_eq!(name.as_deref(), Some("general"));
    assert_eq!(http.calls().len(), 1);
    let name = sender.slack_channel_name("slack:C1", None).await.unwrap();
    assert_eq!(name.as_deref(), Some("general"));
    assert_eq!(http.calls().len(), 1, "cached within the hour");

    *offset.lock().unwrap() = Duration::from_secs(3601);
    http.push(resp(
        200,
        json!({ "ok": true, "channel": { "name": "random", "is_dm": false } }),
    ));
    let name = sender.slack_channel_name("slack:C1", None).await.unwrap();
    assert_eq!(
        name.as_deref(),
        Some("random"),
        "rename shows after the hour"
    );
    assert_eq!(http.calls().len(), 2);

    // Direct chats have no name to cache.
    let name = sender.slack_channel_name("slack:D123", None).await.unwrap();
    assert_eq!(name, None);
    assert_eq!(http.calls().len(), 2, "DM lookup made a request");

    // A failure is not cached: the next call retries.
    *offset.lock().unwrap() = Duration::from_secs(7202);
    http.push(resp(500, json!({})));
    let err = sender
        .slack_channel_name("slack:C1", None)
        .await
        .unwrap_err();
    assert_clean(&err);
    http.push(resp(
        200,
        json!({ "ok": true, "channel": { "name": "general", "is_dm": false } }),
    ));
    let name = sender.slack_channel_name("slack:C1", None).await.unwrap();
    assert_eq!(name.as_deref(), Some("general"));
    assert_eq!(http.calls().len(), 4);
}

#[tokio::test]
async fn paused_linq_whatsapp_and_live_text_compat() {
    let store = FakeStore::new();
    store.set_config(
        "linq-whatsapp",
        "lw1",
        r#"{"provider":"linq-whatsapp","apiKey":"SENT-LW-KEY","signingSecret":"whsec_dGVzdA==","phoneNumber":"+37250000001","allowedMarkets":["EEA"]}"#,
    );
    let http = RecordingHttp::new();
    http.push(resp(200, json!({ "id": "lw-msg-1" })));
    let sender = make_sender(&BTreeMap::new(), store.clone(), http.clone());
    let mut req = send("linq-whatsapp:+37250000007", "lw hi");
    req.idempotency_key = Some("row-key-1");
    req.space_id = None;
    req.address = Some("+37250000007");
    let sent = sender.send(&req).await.unwrap();
    assert_eq!(sent.handle, "lw-msg-1");
    let calls = http.calls();
    assert!(
        calls[0].url.contains("/chats/%2B37250000007/messages"),
        "{}",
        calls[0].url
    );
    assert_eq!(
        calls[0].body,
        json!({ "parts": [{ "type": "text", "body": "lw hi" }] })
    );

    // File rows post text only on this compat path (MSG-4 reading).
    http.push(resp(200, json!({ "id": "lw-msg-2" })));
    let file = SendFile {
        name: "x.png".into(),
        mime_type: "image/png".into(),
        data: vec![1, 2],
    };
    let mut req = file_req("linq-whatsapp:+37250000007", "with file", &file);
    req.address = Some("+37250000007");
    sender.send(&req).await.unwrap();
    let calls = http.calls();
    assert_eq!(
        calls[1].kind, "spec",
        "file must not upload on the compat path"
    );

    // Paused: held with the paused flag, no request.
    store.set_config(
        "linq-whatsapp",
        "lw2",
        r#"{"provider":"linq-whatsapp","enabled":false,"apiKey":"SENT-LW-KEY","signingSecret":"whsec_dGVzdA==","phoneNumber":"+37250000001","allowedMarkets":["EEA"]}"#,
    );
    let err = sender.send(&req).await.unwrap_err();
    assert!(err.paused);
    assert!(!err.permanent);
    assert_clean(&err);
    assert_eq!(http.calls().len(), 2);
}

#[tokio::test]
async fn real_loopback_round_trip_through_reqwest_executor() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_thread = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { break };
            let mut buf = [0u8; 8192];
            let _ = socket.read(&mut buf);
            let text = String::from_utf8_lossy(&buf).to_string();
            seen_thread.lock().unwrap().push(text);
            let body = r#"{"messages":[{"id":"wamid.loop"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes());
        }
    });

    let mut source = whatsapp_env();
    source.insert(
        "WHATSAPP_API_URL".into(),
        format!("http://127.0.0.1:{port}"),
    );
    let registry = Arc::new(
        MessagingRegistry::new(
            &source,
            MessagingMountOptions::default(),
            FakeStore::new() as Arc<dyn MessagingConnections>,
        )
        .unwrap(),
    );
    let sender = PlatformSender::new(registry, Arc::new(ReqwestPlatformHttp::new()));
    let sent = sender
        .send(&send("whatsapp:pn-1:15551234567", "loopback hi"))
        .await
        .unwrap();
    assert_eq!(sent.handle, "wamid.loop");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].contains("/pn-1/messages"), "{}", seen[0]);
    assert!(seen[0].contains("loopback hi"), "{}", seen[0]);
}
