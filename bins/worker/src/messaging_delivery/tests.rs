use std::collections::HashSet;

use super::deliver::{connect_invite_pair, file_artifact_id, is_unsolicited_direct_key};
use super::mirror::{count_artifact_refs, extract_outbound_text};
use super::*;
use std::collections::VecDeque;
use std::sync::Mutex;

struct FakeTransport {
    responses: Mutex<VecDeque<TransportResponse>>,
    calls: Mutex<Vec<RequestSpec>>,
}

impl MessagingTransport for FakeTransport {
    fn execute(&self, spec: &RequestSpec, _timeout: Duration) -> TransportFuture<'_> {
        self.calls.lock().unwrap().push(spec.clone());
        let resp = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("fake transport response queued");
        Box::pin(async move { Ok(resp) })
    }

    fn execute_multipart<'a>(
        &'a self,
        _request: &'a MultipartRequest,
        _timeout: Duration,
    ) -> TransportFuture<'a> {
        let resp = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("fake transport response queued");
        Box::pin(async move { Ok(resp) })
    }

    fn execute_raw<'a>(
        &'a self,
        _request: &'a RawRequest,
        _timeout: Duration,
    ) -> TransportFuture<'a> {
        let resp = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("fake transport response queued");
        Box::pin(async move { Ok(resp) })
    }
}

fn creds() -> EnvProviderCredentials {
    EnvProviderCredentials::from_map(HashMap::from([
        ("TELEGRAM_BOT_TOKEN".to_owned(), "tok123".to_owned()),
        ("SLACK_BOT_TOKEN".to_owned(), "xoxb-test".to_owned()),
        ("SENDBLUE_API_KEY_ID".to_owned(), "kid".to_owned()),
        ("SENDBLUE_API_SECRET".to_owned(), "sec".to_owned()),
        ("WHATSAPP_ACCESS_TOKEN".to_owned(), "wa-token".to_owned()),
        ("WHATSAPP_PHONE_NUMBER_ID".to_owned(), "pn-1".to_owned()),
    ]))
}

#[test]
fn dm_specs_build_per_provider() {
    let c = creds();
    let tg = c
        .spec(&SendTarget::Dm {
            provider: "telegram".into(),
            address: "42".into(),
            dm_thread_id: Some("telegram:42".into()),
            body: "hello".into(),
            idempotency_key: "k1".into(),
        })
        .unwrap();
    assert!(tg.url.contains("bottok123/sendMessage"), "{}", tg.url);
    assert_eq!(tg.body["chat_id"], "42");

    let slack = c
        .spec(&SendTarget::Dm {
            provider: "slack".into(),
            address: "U1".into(),
            dm_thread_id: Some("slack:D9".into()),
            body: "hi".into(),
            idempotency_key: "k2".into(),
        })
        .unwrap();
    assert_eq!(slack.body["channel"], "D9");

    // Slack DMs need the opened conversation id; no fabrication.
    assert!(
        c.spec(&SendTarget::Dm {
            provider: "slack".into(),
            address: "U1".into(),
            dm_thread_id: None,
            body: "hi".into(),
            idempotency_key: "k3".into(),
        })
        .is_err()
    );

    let sb = c
        .spec(&SendTarget::Dm {
            provider: "sendblue".into(),
            address: "+15551234567".into(),
            dm_thread_id: None,
            body: "yo".into(),
            idempotency_key: "k4".into(),
        })
        .unwrap();
    assert_eq!(sb.header("sb-api-key-id"), Some("kid"));
    assert_eq!(sb.body["number"], "+15551234567");

    // WhatsApp groups are not a live thread path.
    assert!(
        c.spec(&SendTarget::Thread {
            provider: "whatsapp".into(),
            thread_id: "whatsapp:123".into(),
            body: "hi".into(),
            idempotency_key: "k5".into(),
        })
        .is_err()
    );
    assert!(
        c.spec(&SendTarget::Dm {
            provider: "carrier-pigeon".into(),
            address: "x".into(),
            dm_thread_id: None,
            body: "hi".into(),
            idempotency_key: "k6".into(),
        })
        .is_err()
    );
}

#[tokio::test]
async fn execute_classifies_provider_answers() {
    let spec = telegram_send_message("tok", "42", "hello");
    let fake = FakeTransport {
        responses: Mutex::new(VecDeque::from([
            TransportResponse {
                status: 503,
                retry_after: None,
                body: Value::Null,
            },
            TransportResponse {
                status: 200,
                retry_after: None,
                body: serde_json::json!({"ok": true, "result": {"message_id": 777}}),
            },
            TransportResponse {
                status: 400,
                retry_after: None,
                body: serde_json::json!({"ok": false, "description": "chat not found"}),
            },
            TransportResponse {
                status: 429,
                retry_after: Some(Duration::from_secs(30)),
                body: Value::Null,
            },
        ])),
        calls: Mutex::new(Vec::new()),
    };
    match super::port::execute_spec(&fake, &spec).await {
        Err(ChatSendError {
            permanent: false, ..
        }) => {}
        other => panic!("503 must be transient, got {}", other.is_ok()),
    }
    let sent = super::port::execute_spec(&fake, &spec).await.unwrap();
    assert_eq!(sent.handle, "777");
    match super::port::execute_spec(&fake, &spec).await {
        Err(ChatSendError {
            permanent: true, ..
        }) => {}
        _ => panic!("400 must be permanent"),
    }
    match super::port::execute_spec(&fake, &spec).await {
        Err(ChatSendError {
            permanent: false,
            retry_after_ms: Some(30_000),
            ..
        }) => {}
        _ => panic!("429 must be transient with retry-after"),
    }
    assert_eq!(fake.calls.lock().unwrap().len(), 4);
}

#[test]
fn unsolicited_and_special_keys_classify() {
    assert!(is_unsolicited_direct_key("invite:abc"));
    assert!(is_unsolicited_direct_key("command:connected:1"));
    assert!(!is_unsolicited_direct_key("msg:m1:text:0"));
    assert_eq!(connect_invite_pair("connect:b1:b2"), Some(("b1", "b2")));
    assert_eq!(file_artifact_id("msg:m1:file:a1"), Some("a1"));
    assert_eq!(file_artifact_id("msg:m1:text:0"), None);
    assert_eq!(provider_of_thread_id("slack:C1"), "slack");
    assert_eq!(provider_of_thread_id("sendblue:g:xx"), "sendblue");
}

#[test]
fn page_links_convert_outside_code() {
    assert_eq!(
        page_links_as_titles("See [the page](page:p1) now.", None),
        "See the page now."
    );
    assert_eq!(
        page_links_as_titles(
            "See [the page](page:p1) now.",
            Some(&|t: &str, id: &str| { format!("[{t}](https://x/{id})") })
        ),
        "See [the page](https://x/p1) now."
    );
    // Fenced and inline code stay as written.
    assert_eq!(
        page_links_as_titles("```\n[a](page:p1)\n```\n[b](page:p2)", None),
        "```\n[a](page:p1)\n```\nb"
    );
    assert_eq!(
        page_links_as_titles("`[a](page:p1)` [b](page:p2)", None),
        "`[a](page:p1)` b"
    );
    // Escaped bracket does not open a link.
    assert_eq!(
        page_links_as_titles("\\[a](page:p1)", None),
        "\\[a](page:p1)"
    );
    // Non-page links untouched.
    assert_eq!(
        page_links_as_titles("[a](https://example.com)", None),
        "[a](https://example.com)"
    );
}

#[test]
fn extract_text_products_and_linked_pages() {
    let linked: HashSet<String> = ["p1".to_owned()].into_iter().collect();
    let blocks = serde_json::json!([
        {"kind": "text", "text": "Intro [Pg](page:p1)"},
        {"kind": "products", "items": [
            {"title": "Widget", "variant": "Large", "price": "$5", "inStock": false, "store": "Shop", "href": "https://x.test/w"}
        ]},
        {"kind": "page", "pageId": "p1", "title": "Linked Page"},
        {"kind": "page", "pageId": "p2", "title": "Solo Page"},
        {"kind": "app"},
        {"kind": "image", "artifactId": "a1"}
    ]);
    let text = extract_outbound_text(&blocks, &linked, None, None);
    assert_eq!(
        text,
        "Intro Pg\nWidget (Large): $5, out of stock (Shop) (https://x.test/w)\nSolo Page\nA connected app sent a card. (Open it in the app.)"
    );
    assert_eq!(count_artifact_refs(&blocks), 1);
}
