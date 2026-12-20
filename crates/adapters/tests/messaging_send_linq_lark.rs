//! MSG-6 acceptance cases 1–9 (plan
//! `docs/plans/muse/messaging/MSG-6-send-linq-lark.md`): exact
//! requests for Linq / Linq WhatsApp / Lark, idempotency keys,
//! the L4/L7/L12 classification tables, thread-id forms, the
//! accepted-without-id refusal, direct opening per platform, the
//! Lark token cache under a test clock, paused connections, and
//! the no-secret-in-errors sweep.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use rakazo_adapters::messaging_registry::MessagingRegistry;
use rakazo_adapters::messaging_rest::{
    MessagingMountOptions, RequestSpec, decode_lark_thread_id, encode_lark_thread_id,
};
use rakazo_adapters::messaging_send::http::{
    HttpFuture, MultipartRequest, PlatformHttp, RawRequest, RawResponse,
};
use rakazo_adapters::messaging_send::{PlatformSender, SendError, SendFile, SendRequest};
use rakazo_core::messaging_connections::{
    MessagingConnections, MessagingConnectionsFuture, MessagingInstallationRecord,
    MessagingInstallationSummary, ProviderConfigRecord,
};

const TOKENS: [&str; 7] = [
    "SENT-LINQ-KEY",
    "SENT-LW-KEY",
    "SENT-LARK-SECRET",
    "SENT-LARK-IDX",
    "+15550100001",
    "SENT-BODY-TEXT",
    "test-token-xyz",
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
            body: json!({ "fields": request.text_fields }),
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
        _id: &'a str,
        _provider: &'a str,
        _space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>> {
        Box::pin(async move { Ok(None) })
    }
    fn installation_by_workspace<'a>(
        &'a self,
        _provider: &'a str,
        _workspace_id: &'a str,
        _space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>> {
        Box::pin(async move { Ok(None) })
    }
    fn installations<'a>(
        &'a self,
        _provider: &'a str,
    ) -> MessagingConnectionsFuture<'a, Vec<MessagingInstallationSummary>> {
        Box::pin(async move { Ok(Vec::new()) })
    }
}

fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn linq_env() -> BTreeMap<String, String> {
    env_map(&[
        ("LINQ_API_KEY", "SENT-LINQ-KEY"),
        ("LINQ_SIGNING_SECRET", "linq-signing"),
        ("LINQ_PHONE_NUMBER", "+15550100001"),
    ])
}

fn linq_wa_env() -> BTreeMap<String, String> {
    env_map(&[
        ("LINQ_WHATSAPP_API_KEY", "SENT-LW-KEY"),
        ("LINQ_WHATSAPP_SIGNING_SECRET", "whsec_dGVzdA=="),
        ("LINQ_WHATSAPP_PHONE_NUMBER", "+37250000001"),
        ("LINQ_WHATSAPP_ALLOWED_MARKETS", "EEA"),
    ])
}

fn lark_env() -> BTreeMap<String, String> {
    env_map(&[
        ("LARK_APP_ID", "SENT-LARK-IDX"),
        ("LARK_APP_SECRET", "SENT-LARK-SECRET"),
        ("LARK_VERIFICATION_TOKEN", "vt"),
    ])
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
        idempotency_key: Some("row-key-1"),
    }
}

#[tokio::test]
async fn linq_text_exact_requests_and_transport() {
    let http = RecordingHttp::new();
    http.push(resp(
        200,
        json!({ "message": { "id": "m1", "service": "iMessage" }, "chat_id": "chat-1" }),
    ));
    let sender = make_sender(&linq_env(), FakeStore::new(), http.clone());
    let sent = sender
        .send(&send("linq:chat-1", "hello linq"))
        .await
        .unwrap();
    assert_eq!(sent.handle, "m1");
    assert_eq!(sent.transport.as_deref(), Some("iMessage"));
    let calls = http.calls();
    assert_eq!(
        calls[0].url,
        "https://api.linqapp.com/api/partner/v3/chats/chat-1/messages"
    );
    assert!(
        calls[0]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer SENT-LINQ-KEY")
    );
    assert_eq!(
        calls[0].body,
        json!({ "message": { "parts": [{ "type": "text", "value": "hello linq" }], "idempotency_key": "row-key-1" } })
    );

    // Pending first message: creates from the connection's line.
    http.push(resp(
        200,
        json!({ "message": { "id": "m2" }, "chat_id": "chat-9" }),
    ));
    sender
        .send(&send("linq:pending:+15551234567", "first"))
        .await
        .unwrap();
    let calls = http.calls();
    assert_eq!(
        calls[1].url,
        "https://api.linqapp.com/api/partner/v3/messages"
    );
    assert_eq!(calls[1].body["from"], json!("+15550100001"));
    assert_eq!(calls[1].body["to"], json!(["+15551234567"]));
}

#[tokio::test]
async fn linq_thread_id_forms_and_malformed() {
    let http = RecordingHttp::new();
    let sender = make_sender(&linq_env(), FakeStore::new(), http.clone());
    for thread in ["linq:c1:dm", "linq:c1:group"] {
        http.push(resp(200, json!({ "message": { "id": "m" } })));
        sender.send(&send(thread, "x")).await.unwrap();
    }
    let calls = http.calls();
    assert!(
        calls[0].url.ends_with("/v3/chats/c1/messages"),
        "{}",
        calls[0].url
    );
    assert!(
        calls[1].url.ends_with("/v3/chats/c1/messages"),
        "{}",
        calls[1].url
    );

    for bad in ["linq:c1:bad", "linq:", "linq:pending:"] {
        let before = http.calls().len();
        let err = sender.send(&send(bad, "x")).await.unwrap_err();
        assert!(!err.permanent, "{bad} should be transient-invalid");
        assert_clean(&err);
        assert_eq!(http.calls().len(), before, "{bad} reached the wire");
    }
}

#[tokio::test]
async fn linq_file_upload_sequence() {
    let http = RecordingHttp::new();
    http.push(resp(
        200,
        json!({
            "upload_url": "https://uploads.linq.test/put/1",
            "http_method": "PUT",
            "required_headers": { "x-test": "1" },
            "attachment_id": "att-1",
        }),
    ));
    http.push(resp(200, json!({})));
    http.push(resp(200, json!({ "message": { "id": "m3" } })));
    let sender = make_sender(&linq_env(), FakeStore::new(), http.clone());
    let file = SendFile {
        name: "pic.png".into(),
        mime_type: "image/png".into(),
        data: vec![9, 9, 9],
    };
    let mut req = send("linq:chat-1", "see attached");
    req.file = Some(&file);
    sender.send(&req).await.unwrap();
    let calls = http.calls();
    assert_eq!(calls.len(), 3);
    assert!(
        calls[0].url.ends_with("/v3/attachments"),
        "{}",
        calls[0].url
    );
    assert_eq!(calls[0].body["size_bytes"], json!(3));
    assert_eq!(calls[1].kind, "raw");
    assert_eq!(calls[1].url, "https://uploads.linq.test/put/1");
    assert_eq!(
        calls[2].body["message"]["parts"],
        json!([
            { "type": "text", "value": "see attached" },
            { "type": "media", "attachment_id": "att-1" },
        ])
    );
}

#[tokio::test]
async fn linq_typing_receipt_posts_to_chat() {
    let http = RecordingHttp::new();
    http.push(resp(200, json!({})));
    let sender = make_sender(&linq_env(), FakeStore::new(), http.clone());
    sender.acknowledge("linq:chat-1", "m1", None).await;
    let calls = http.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].url.ends_with("/v3/chats/chat-1/typing"),
        "{}",
        calls[0].url
    );
}

#[tokio::test]
async fn linq_whatsapp_text_rules() {
    let http = RecordingHttp::new();
    http.push(resp(200, json!({ "id": "lw-1" })));
    let sender = make_sender(&linq_wa_env(), FakeStore::new(), http.clone());
    let sent = sender
        .send(&send("linq-whatsapp:chat:+37250000007", "  wa text  "))
        .await
        .unwrap();
    assert_eq!(sent.handle, "lw-1");
    let calls = http.calls();
    assert_eq!(
        calls[0].url,
        "https://whatsapp.messages.api.linqapp.com/v1/chats/chat%3A%2B37250000007/messages"
    );
    assert!(
        calls[0]
            .headers
            .iter()
            .any(|(k, v)| k == "idempotency-key" && v == "row-key-1")
    );
    assert_eq!(
        calls[0].body,
        json!({ "parts": [{ "type": "text", "body": "wa text" }] }),
        "text is trimmed"
    );

    // Empty after trim: permanent, no request.
    let before = http.calls().len();
    let err = sender
        .send(&send("linq-whatsapp:c1", "   "))
        .await
        .unwrap_err();
    assert!(err.permanent);
    assert_eq!(err.message, "Linq WhatsApp message text cannot be empty");
    assert_eq!(http.calls().len(), before);

    // Accepted without an id retries (L6).
    http.push(resp(200, json!({ "status": "queued" })));
    let err = sender
        .send(&send("linq-whatsapp:c1", "x"))
        .await
        .unwrap_err();
    assert!(!err.permanent);
    assert_eq!(err.message, "Linq WhatsApp response omitted message id");

    // Reply-only: opening refuses permanently, no request.
    let err = sender
        .open_direct_thread("linq-whatsapp", "+37250000007", None)
        .await
        .unwrap_err();
    assert!(err.permanent);
    assert_eq!(
        err.message,
        "Linq WhatsApp is reply-only; wait for an inbound customer message before sending."
    );
    assert_clean(&err);
}

#[tokio::test]
async fn classification_tables_l4_l7_l12() {
    // Linq (L4).
    for (status, permanent) in [
        (400, true),
        (401, true),
        (403, true),
        (404, true),
        (422, true),
        (402, false),
        (500, false),
    ] {
        let http = RecordingHttp::new();
        http.push(resp(status, json!({ "error": "nope" })));
        let sender = make_sender(&linq_env(), FakeStore::new(), http.clone());
        let err = sender
            .send(&send("linq:c1", "SENT-BODY-TEXT"))
            .await
            .unwrap_err();
        assert_eq!(err.permanent, permanent, "linq HTTP {status}");
        assert_clean(&err);
        assert_eq!(http.calls().len(), 1);
    }
    let http = RecordingHttp::new();
    http.push(resp_retry(429, json!({}), 2));
    let sender = make_sender(&linq_env(), FakeStore::new(), http.clone());
    let err = sender.send(&send("linq:c1", "x")).await.unwrap_err();
    assert!(!err.permanent);
    assert_eq!(err.retry_after_ms, Some(2000));

    // Linq WhatsApp (L7).
    for (status, code, permanent) in [
        (400, 2036, true),
        (400, 1500, true),
        (400, 2500, true),
        (400, 3500, false),
        (400, 4500, true),
        (404, -1, true),
        (400, -1, true),
        (429, 3500, false),
        (503, 1500, false),
    ] {
        let http = RecordingHttp::new();
        let body = if code >= 0 {
            json!({ "error": { "code": code, "message": "vendor text" } })
        } else {
            json!({ "error": { "message": "vendor text" } })
        };
        http.push(resp(status, body));
        let sender = make_sender(&linq_wa_env(), FakeStore::new(), http.clone());
        let err = sender
            .send(&send("linq-whatsapp:c1", "SENT-BODY-TEXT"))
            .await
            .unwrap_err();
        assert_eq!(err.permanent, permanent, "lw HTTP {status} code {code}");
        assert_clean(&err);
        assert_eq!(http.calls().len(), 1);
    }

    // Lark (L12): nothing permanent.
    for (status, body) in [
        (200, json!({ "code": 99991663, "msg": "bad token" })),
        (200, json!({ "code": 230001, "msg": "nope" })),
        (401, json!({})),
        (500, json!({ "code": 0 })),
    ] {
        let http = RecordingHttp::new();
        http.push(resp(
            200,
            json!({ "code": 0, "tenant_access_token": "test-token-xyz", "expire": 7200 }),
        ));
        http.push(resp(status, body));
        let sender = make_sender(&lark_env(), FakeStore::new(), http.clone());
        let err = sender
            .send(&send(
                &encode_lark_thread_id("oc_1", None),
                "SENT-BODY-TEXT",
            ))
            .await
            .unwrap_err();
        assert!(!err.permanent, "lark nothing is permanent");
        assert_clean(&err);
    }
}

fn token_ok() -> Result<RawResponse, String> {
    resp(
        200,
        json!({ "code": 0, "tenant_access_token": "test-token-xyz", "expire": 7200 }),
    )
}

#[tokio::test]
async fn lark_send_exact_request_and_uuid() {
    let http = RecordingHttp::new();
    http.push(token_ok());
    http.push(resp(
        200,
        json!({ "code": 0, "data": { "message_id": "om_1" } }),
    ));
    let sender = make_sender(&lark_env(), FakeStore::new(), http.clone());
    let thread = encode_lark_thread_id("oc_1", None);
    let sent = sender.send(&send(&thread, "lark hi")).await.unwrap();
    assert_eq!(sent.handle, "om_1");
    let calls = http.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0].url,
        "https://open.feishu.cn/open-apis/auth/v3/tenant_access_token/internal"
    );
    assert_eq!(
        calls[0].body,
        json!({ "app_id": "SENT-LARK-IDX", "app_secret": "SENT-LARK-SECRET" })
    );
    assert_eq!(
        calls[1].url,
        "https://open.feishu.cn/open-apis/im/v1/messages?receive_id_type=chat_id"
    );
    assert_eq!(calls[1].body["receive_id"], json!("oc_1"));
    assert_eq!(calls[1].body["msg_type"], json!("post"));
    let uuid = calls[1].body["uuid"].as_str().unwrap();
    assert_eq!(uuid.len(), 32);
    assert!(
        uuid.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );

    // Larksuite domain switches the host.
    let mut source = lark_env();
    source.insert("LARK_DOMAIN".into(), "lark".into());
    let http = RecordingHttp::new();
    http.push(token_ok());
    http.push(resp(
        200,
        json!({ "code": 0, "data": { "message_id": "om_2" } }),
    ));
    let sender = make_sender(&source, FakeStore::new(), http.clone());
    sender.send(&send(&thread, "hi")).await.unwrap();
    assert_eq!(
        http.calls()[1].url,
        "https://open.larksuite.com/open-apis/im/v1/messages?receive_id_type=chat_id"
    );
}

#[tokio::test]
async fn lark_token_cached_shared_and_refetched() {
    let base = Instant::now();
    let offset = Arc::new(Mutex::new(Duration::ZERO));
    let clock = {
        let offset = offset.clone();
        move || base + *offset.lock().unwrap()
    };
    let http = RecordingHttp::new();
    http.push(token_ok());
    http.push(resp(
        200,
        json!({ "code": 0, "data": { "message_id": "om_1" } }),
    ));
    http.push(resp(
        200,
        json!({ "code": 0, "data": { "message_id": "om_2" } }),
    ));
    let sender =
        make_sender(&lark_env(), FakeStore::new(), http.clone()).with_clock(Arc::new(clock));
    let thread = encode_lark_thread_id("oc_1", None);

    // Two sends in flight together ask for the token once.
    let req_one = send(&thread, "one");
    let req_two = send(&thread, "two");
    let (a, b) = tokio::join!(sender.send(&req_one), sender.send(&req_two));
    a.unwrap();
    b.unwrap();
    let token_calls = http
        .calls()
        .iter()
        .filter(|c| c.url.contains("tenant_access_token"))
        .count();
    assert_eq!(token_calls, 1, "parallel sends must share one token fetch");

    // After expiry a fresh token is fetched.
    *offset.lock().unwrap() = Duration::from_secs(7201);
    http.push(token_ok());
    http.push(resp(
        200,
        json!({ "code": 0, "data": { "message_id": "om_3" } }),
    ));
    sender.send(&send(&thread, "three")).await.unwrap();
    let token_calls = http
        .calls()
        .iter()
        .filter(|c| c.url.contains("tenant_access_token"))
        .count();
    assert_eq!(token_calls, 2);

    // A refused token is not cached: the next send asks again once.
    *offset.lock().unwrap() = Duration::from_secs(7201 + 7201);
    http.push(resp(200, json!({ "code": 99991663, "msg": "bad app" })));
    let err = sender.send(&send(&thread, "four")).await.unwrap_err();
    assert!(!err.permanent);
    assert_clean(&err);
    http.push(token_ok());
    http.push(resp(
        200,
        json!({ "code": 0, "data": { "message_id": "om_4" } }),
    ));
    sender.send(&send(&thread, "four")).await.unwrap();
    let token_calls = http
        .calls()
        .iter()
        .filter(|c| c.url.contains("tenant_access_token"))
        .count();
    assert_eq!(token_calls, 4, "refusal must not be cached");
}

#[tokio::test]
async fn lark_direct_and_group_thread_rules() {
    let http = RecordingHttp::new();
    http.push(token_ok());
    http.push(resp(
        200,
        json!({ "code": 0, "data": { "chat_id": "oc_dm" } }),
    ));
    let sender = make_sender(&lark_env(), FakeStore::new(), http.clone());
    let thread = sender
        .open_direct_thread("lark", "ou_user1", None)
        .await
        .unwrap();
    assert_eq!(thread, encode_lark_thread_id("oc_dm", None));
    let calls = http.calls();
    assert!(
        calls[1].url.contains("/im/v1/chats?user_id_type=open_id"),
        "{}",
        calls[1].url
    );
    assert_eq!(calls[1].body["chat_mode"], json!("p2p"));
    assert_eq!(calls[1].body["user_id_list"], json!(["ou_user1"]));

    // Thread reply inside the opened DM chat is allowed...
    http.push(resp(
        200,
        json!({ "code": 0, "data": { "message_id": "om_9" } }),
    ));
    let threaded = encode_lark_thread_id("oc_dm", Some("omt_1"));
    sender.send(&send(&threaded, "in thread")).await.unwrap();

    // ...but in a group chat this process never opened it refuses.
    let before = http.calls().len();
    let grouped = encode_lark_thread_id("oc_group", Some("omt_2"));
    let err = sender.send(&send(&grouped, "x")).await.unwrap_err();
    assert!(err.permanent);
    assert_eq!(err.message, "Lark group thread replies are not supported");
    assert_eq!(http.calls().len(), before);

    // No chat id in the create answer errors with the TS text.
    let http = RecordingHttp::new();
    http.push(token_ok());
    http.push(resp(200, json!({ "code": 0, "data": {} })));
    let sender = make_sender(&lark_env(), FakeStore::new(), http.clone());
    let err = sender
        .open_direct_thread("lark", "ou_user1", None)
        .await
        .unwrap_err();
    assert_eq!(err.message, "Lark did not return a direct chat ID");
    assert_clean(&err);
}

#[tokio::test]
async fn lark_content_byte_cap() {
    let http = RecordingHttp::new();
    http.push(token_ok());
    http.push(resp(
        200,
        json!({ "code": 0, "data": { "message_id": "om_1" } }),
    ));
    let sender = make_sender(&lark_env(), FakeStore::new(), http.clone());
    let long = "word ".repeat(10_000);
    sender
        .send(&send(&encode_lark_thread_id("oc_1", None), &long))
        .await
        .unwrap();
    let calls = http.calls();
    let content = calls[1].body["content"].as_str().unwrap();
    assert!(
        content.len() <= 28_000,
        "content {} bytes over the cap",
        content.len()
    );
}

#[tokio::test]
async fn paused_linq_connection_holds_send() {
    let store = FakeStore::new();
    store.set_config(
        "linq",
        "v1",
        r#"{"provider":"linq","enabled":false,"apiKey":"SENT-LINQ-KEY","signingSecret":"s","phoneNumber":"+15550100001"}"#,
    );
    let http = RecordingHttp::new();
    let sender = make_sender(&BTreeMap::new(), store, http.clone());
    let err = sender
        .send(&send("linq:c1", "SENT-BODY-TEXT"))
        .await
        .unwrap_err();
    assert!(err.paused);
    assert!(!err.permanent);
    assert_clean(&err);
    assert!(http.calls().is_empty());
}

#[tokio::test]
async fn idempotency_keys_deterministic_and_clamped() {
    // Linq: same row twice, same key; long keys clamp and differ.
    let http = RecordingHttp::new();
    let sender = make_sender(&linq_env(), FakeStore::new(), http.clone());
    for _ in 0..2 {
        http.push(resp(200, json!({ "message": { "id": "m" } })));
        sender.send(&send("linq:c1", "x")).await.unwrap();
    }
    let calls = http.calls();
    assert_eq!(
        calls[0].body["message"]["idempotency_key"],
        calls[1].body["message"]["idempotency_key"]
    );

    let long_a = format!("{}-a", "k".repeat(300));
    let long_b = format!("{}-b", "k".repeat(300));
    for (key, idx) in [(&long_a, 2usize), (&long_b, 3usize)] {
        http.push(resp(200, json!({ "message": { "id": "m" } })));
        let mut req = send("linq:c1", "x");
        req.idempotency_key = Some(key);
        sender.send(&req).await.unwrap();
        let calls = http.calls();
        let clamped = calls[idx].body["message"]["idempotency_key"]
            .as_str()
            .unwrap();
        assert!(clamped.chars().count() <= 255, "clamped key too long");
        assert!(clamped.ends_with(if idx == 2 { "-a" } else { "-b" }) || clamped.contains(':'));
    }
    let calls = http.calls();
    assert_ne!(
        calls[2].body["message"]["idempotency_key"], calls[3].body["message"]["idempotency_key"],
        "different long keys must clamp differently"
    );

    // Lark uuid: 32 hex chars, deterministic per key.
    let http = RecordingHttp::new();
    http.push(token_ok());
    let sender = make_sender(&lark_env(), FakeStore::new(), http.clone());
    for _ in 0..2 {
        http.push(resp(
            200,
            json!({ "code": 0, "data": { "message_id": "om" } }),
        ));
        sender
            .send(&send(&encode_lark_thread_id("oc_1", None), "x"))
            .await
            .unwrap();
    }
    let calls = http.calls();
    let uuids: Vec<&str> = calls
        .iter()
        .filter_map(|c| c.body.get("uuid").and_then(Value::as_str))
        .collect();
    assert_eq!(uuids.len(), 2);
    assert_eq!(uuids[0], uuids[1], "same row key, same uuid");
    assert_eq!(uuids[0].len(), 32);

    // Thread-id round trips (L3/L11 forms).
    let decoded = decode_lark_thread_id(&encode_lark_thread_id("oc_1", Some("omt_9"))).unwrap();
    assert_eq!(decoded.chat_id, "oc_1");
    assert_eq!(decoded.thread_id.as_deref(), Some("omt_9"));
}
