//! MSG-9 signed-fixture decode cases: one accepted and one
//! forged webhook per platform (WhatsApp, Sendblue, Linq,
//! Linq WhatsApp, Lark), each checked through the public
//! `decode` entry over the raw bytes.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::json;
use sha2::{Digest, Sha256};

use rakazo_adapters::messaging_receive::lark::LarkState;
use rakazo_adapters::messaging_receive::whatsapp::WhatsAppState;
use rakazo_adapters::messaging_receive::{
    AlbumCollector, DecodeCtx, Decoded, Installation, NameLookup, PlatformConfig, PlatformFamily,
    Refused, SinkFailure, SlackInstallations, decode,
};
use rakazo_adapters::messaging_rest::{standard_webhook_signature, whatsapp_hub_signature};
use rakazo_adapters::messaging_twa::MessagingInboundEvent;
use rakazo_adapters::object_storage::BoxFuture;

const NOW: i64 = 1_700_000_000;

struct NoInstallations;

impl SlackInstallations for NoInstallations {
    fn get<'a>(
        &'a self,
        _workspace_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Installation>, SinkFailure>> {
        Box::pin(async { Ok(None) })
    }

    fn remove<'a>(&'a self, _workspace_id: &'a str) -> BoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async { Ok(()) })
    }
}

struct NoNames;

impl NameLookup for NoNames {
    fn channel_name<'a>(
        &'a self,
        _token: &'a str,
        _channel_id: &'a str,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn user_name<'a>(
        &'a self,
        _token: &'a str,
        _user_id: &'a str,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
}

fn config(family: PlatformFamily, options: &[(&str, &str)]) -> PlatformConfig {
    PlatformConfig {
        provider: "test".to_owned(),
        adapter_name: "test".to_owned(),
        family,
        groups_enabled: true,
        workspace_mode: false,
        signing_secret: None,
        webhook_secret: None,
        bot_token: None,
        bot_username: None,
        bot_user_id: None,
        bot_id: None,
        options: options
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    }
}

fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn first_message(decoded: &Decoded) -> &rakazo_adapters::messaging_twa::MessagingInboundMessage {
    match decoded {
        Decoded::Events(events) => events.iter().find_map(|event| match event {
            MessagingInboundEvent::Message(message) => Some(message),
            MessagingInboundEvent::Status(_) => None,
        }),
        _ => None,
    }
    .expect("one message event")
}

fn refused_status(decoded: &Decoded) -> (u16, &str) {
    match decoded {
        Decoded::Refused(Refused { status, text }) => (*status, text),
        _ => panic!("expected a refusal"),
    }
}

async fn run(platform: &PlatformConfig, hdrs: &BTreeMap<String, String>, body: &[u8]) -> Decoded {
    let whatsapp = WhatsAppState::new();
    run_with_whatsapp(platform, hdrs, body, &whatsapp).await
}

async fn run_with_whatsapp(
    platform: &PlatformConfig,
    hdrs: &BTreeMap<String, String>,
    body: &[u8],
    whatsapp: &WhatsAppState,
) -> Decoded {
    let albums = AlbumCollector::new();
    let installations = NoInstallations;
    let names = NoNames;
    let lark = LarkState::new();
    let teams = rakazo_adapters::messaging_receive::teams::TeamsState::new();
    let mut ctx = DecodeCtx {
        albums: &albums,
        installations: &installations,
        names: &names,
        budget: Default::default(),
        lark: &lark,
        whatsapp,
        teams: &teams,
    };
    decode(platform, hdrs, body, NOW, &mut ctx).await
}

#[tokio::test]
async fn whatsapp_signed_text_and_forged_signature() {
    let platform = config(
        PlatformFamily::WhatsApp,
        &[("whatsappAppSecret", "wa-app-secret")],
    );
    let body = json!({
        "object": "whatsapp_business_account",
        "entry": [{
            "changes": [{
                "field": "messages",
                "value": {
                    "metadata": { "phone_number_id": "123" },
                    "messages": [{
                        "from": "33612345678",
                        "id": "wamid.1",
                        "timestamp": "1700000000",
                        "type": "text",
                        "text": { "body": "hello whatsapp" }
                    }],
                    "contacts": [{
                        "wa_id": "33612345678",
                        "profile": { "name": "Ada" }
                    }]
                }
            }]
        }]
    })
    .to_string();
    let signature = whatsapp_hub_signature("wa-app-secret", &body);
    let hdrs = headers(&[("x-hub-signature-256", &signature)]);
    let decoded = run(&platform, &hdrs, body.as_bytes()).await;
    let message = first_message(&decoded);
    assert_eq!(message.provider, "whatsapp");
    assert_eq!(message.content, "hello whatsapp");
    assert_eq!(message.thread_id, "whatsapp:123:33612345678");
    assert_eq!(message.from, "33612345678");
    assert_eq!(message.from_label.as_deref(), Some("Ada"));

    let forged = headers(&[("x-hub-signature-256", "sha256=deadbeef")]);
    let decoded = run(&platform, &forged, body.as_bytes()).await;
    assert_eq!(refused_status(&decoded), (401, "Invalid signature"));
}

#[tokio::test]
async fn sendblue_signed_direct_and_forged_secret() {
    let platform = config(
        PlatformFamily::Sendblue,
        &[("sendblueSigningSecret", "sb-secret")],
    );
    let body = json!({
        "service": "iMessage",
        "message_handle": "sb-handle-1",
        "content": "hello sendblue",
        "from_number": "+15559876543",
        "to_number": "+15551234567"
    })
    .to_string();
    let hdrs = headers(&[("sb-signing-secret", "sb-secret")]);
    let decoded = run(&platform, &hdrs, body.as_bytes()).await;
    let message = first_message(&decoded);
    assert_eq!(message.provider, "sendblue");
    assert_eq!(message.content, "hello sendblue");
    assert_eq!(message.handle, "sb-handle-1");

    let forged = headers(&[("sb-signing-secret", "wrong")]);
    let decoded = run(&platform, &forged, body.as_bytes()).await;
    assert_eq!(refused_status(&decoded), (401, "Unauthorized"));
}

fn standard_webhook_headers(secret: &str, body: &str) -> BTreeMap<String, String> {
    let timestamp = NOW.to_string();
    let signature = standard_webhook_signature(secret, "msg-id-1", &timestamp, body)
        .expect("valid test secret");
    headers(&[
        ("webhook-id", "msg-id-1"),
        ("webhook-timestamp", &timestamp),
        ("webhook-signature", &signature),
    ])
}

fn whsec_secret() -> String {
    format!("whsec_{}", BASE64.encode([7u8; 32]))
}

#[tokio::test]
async fn linq_signed_received_and_forged_signature() {
    let secret = whsec_secret();
    let platform = config(
        PlatformFamily::Linq,
        &[
            ("linqSigningSecret", &secret),
            ("linqPhoneNumber", "+15551234567"),
        ],
    );
    let body = json!({
        "event_type": "message.received",
        "data": {
            "id": "m1",
            "direction": "inbound",
            "chat": {
                "id": "c1",
                "is_group": false,
                "owner_handle": { "handle": "+15551234567" }
            },
            "sender_handle": { "handle": "+15559876543" },
            "parts": [{ "type": "text", "text": "hello linq" }]
        }
    })
    .to_string();
    let hdrs = standard_webhook_headers(&secret, &body);
    let decoded = run(&platform, &hdrs, body.as_bytes()).await;
    let message = first_message(&decoded);
    assert_eq!(message.provider, "linq");
    assert_eq!(message.content, "hello linq");
    assert_eq!(message.thread_id, "linq:c1");
    assert_eq!(message.from, "+15559876543");

    let forged = headers(&[
        ("webhook-id", "msg-id-1"),
        ("webhook-timestamp", &NOW.to_string()),
        ("webhook-signature", "v1,AAAA"),
    ]);
    let decoded = run(&platform, &forged, body.as_bytes()).await;
    assert_eq!(refused_status(&decoded), (401, "Invalid Linq webhook"));
}

#[tokio::test]
async fn linq_whatsapp_signed_received_and_forged_signature() {
    let secret = whsec_secret();
    let platform = config(
        PlatformFamily::LinqWhatsApp,
        &[
            ("linqWhatsappSigningSecret", &secret),
            ("linqWhatsappPhoneNumber", "+33698765432"),
            ("linqWhatsappAllowedMarkets", "FR"),
        ],
    );
    let body = json!({
        "type": "message.received",
        "data": {
            "message": {
                "id": "mw1",
                "direction": "inbound",
                "from": "+33698765432",
                "customer": "33612345678",
                "customer_kind": "phone_number",
                "chat_id": "chat1",
                "parts": [{ "type": "text", "body": "hello linq whatsapp" }]
            }
        }
    })
    .to_string();
    let hdrs = standard_webhook_headers(&secret, &body);
    let decoded = run(&platform, &hdrs, body.as_bytes()).await;
    let message = first_message(&decoded);
    assert_eq!(message.provider, "linq-whatsapp");
    assert_eq!(message.content, "hello linq whatsapp");
    assert_eq!(message.thread_id, "linq-whatsapp:chat1");

    let forged = headers(&[
        ("webhook-id", "msg-id-1"),
        ("webhook-timestamp", &NOW.to_string()),
        ("webhook-signature", "v1,AAAA"),
    ]);
    let decoded = run(&platform, &forged, body.as_bytes()).await;
    assert_eq!(
        refused_status(&decoded),
        (401, "Invalid Linq WhatsApp webhook signature")
    );
}

#[tokio::test]
async fn lark_url_verification_and_bad_token() {
    let platform = config(PlatformFamily::Lark, &[("larkVerificationToken", "tok123")]);
    let body = json!({
        "type": "url_verification",
        "token": "tok123",
        "challenge": "abc123"
    })
    .to_string();
    let decoded = run(&platform, &headers(&[]), body.as_bytes()).await;
    match &decoded {
        Decoded::Challenge(value) => assert_eq!(value["challenge"], "abc123"),
        _ => panic!("expected a challenge"),
    }

    let forged_body = json!({
        "type": "url_verification",
        "token": "wrong",
        "challenge": "abc123"
    })
    .to_string();
    let decoded = run(&platform, &headers(&[]), forged_body.as_bytes()).await;
    assert_eq!(refused_status(&decoded).0, 403);
}

#[tokio::test]
async fn lark_signed_event_and_forged_signature() {
    let platform = config(
        PlatformFamily::Lark,
        &[
            ("larkEncryptKey", "ekey123"),
            ("larkVerificationToken", "tok123"),
        ],
    );
    let body = json!({
        "header": {
            "token": "tok123",
            "event_type": "im.message.receive_v1"
        },
        "event": {
            "sender": { "sender_id": { "open_id": "ou_user" } },
            "message": {
                "message_id": "om1",
                "chat_id": "oc1",
                "chat_type": "p2p",
                "message_type": "text",
                "content": "{\"text\":\"hello lark\"}"
            }
        }
    })
    .to_string();
    let timestamp = NOW.to_string();
    let mut hasher = Sha256::new();
    hasher.update(timestamp.as_bytes());
    hasher.update(b"nonce1");
    hasher.update(b"ekey123");
    hasher.update(body.as_bytes());
    let signature: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let hdrs = headers(&[
        ("x-lark-request-timestamp", &timestamp),
        ("x-lark-request-nonce", "nonce1"),
        ("x-lark-signature", &signature),
    ]);
    let decoded = run(&platform, &hdrs, body.as_bytes()).await;
    let message = first_message(&decoded);
    assert_eq!(message.provider, "lark");
    assert_eq!(message.content, "hello lark");
    assert_eq!(message.handle, "om1");

    let forged = headers(&[
        ("x-lark-request-timestamp", &timestamp),
        ("x-lark-request-nonce", "nonce1"),
        ("x-lark-signature", "deadbeef"),
    ]);
    let decoded = run(&platform, &forged, body.as_bytes()).await;
    assert_eq!(refused_status(&decoded).0, 403);
}

#[tokio::test]
async fn lark_encrypted_challenge_round_trip_and_broken_padding() {
    use aes::cipher::{BlockEncrypt, KeyInit};

    let platform = config(
        PlatformFamily::Lark,
        &[
            ("larkEncryptKey", "ekey123"),
            ("larkVerificationToken", "tok123"),
        ],
    );
    let encrypt = |plain: &[u8], corrupt: bool| {
        let key = Sha256::digest(b"ekey123");
        let cipher = aes::Aes256::new_from_slice(&key).expect("key");
        let iv = [9u8; 16];
        let pad = 16 - plain.len() % 16;
        let mut padded = plain.to_vec();
        padded.extend(std::iter::repeat_n(pad as u8, pad));
        let mut out = iv.to_vec();
        let mut previous = iv;
        for chunk in padded.as_chunks::<16>().0 {
            let mut block = aes::cipher::generic_array::GenericArray::clone_from_slice(chunk);
            for (index, byte) in block.iter_mut().enumerate() {
                *byte ^= previous[index];
            }
            cipher.encrypt_block(&mut block);
            out.extend_from_slice(&block);
            previous = block.into();
        }
        if corrupt {
            let last = out.len() - 1;
            out[last] ^= 0xff;
        }
        BASE64.encode(out)
    };
    let signed_headers = |body: &str| {
        let timestamp = NOW.to_string();
        let mut hasher = Sha256::new();
        hasher.update(timestamp.as_bytes());
        hasher.update(b"nonce1");
        hasher.update(b"ekey123");
        hasher.update(body.as_bytes());
        let signature: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        headers(&[
            ("x-lark-request-timestamp", &timestamp),
            ("x-lark-request-nonce", "nonce1"),
            ("x-lark-signature", &signature),
        ])
    };
    let inner = json!({
        "type": "url_verification",
        "token": "tok123",
        "challenge": "enc-chal"
    })
    .to_string();
    let body = json!({ "encrypt": encrypt(inner.as_bytes(), false) }).to_string();
    let decoded = run(&platform, &signed_headers(&body), body.as_bytes()).await;
    match &decoded {
        Decoded::Challenge(value) => assert_eq!(value["challenge"], "enc-chal"),
        _ => panic!("expected a challenge"),
    }

    let broken = json!({ "encrypt": encrypt(inner.as_bytes(), true) }).to_string();
    let decoded = run(&platform, &signed_headers(&broken), broken.as_bytes()).await;
    assert_eq!(refused_status(&decoded).0, 403);
}

#[tokio::test]
async fn whatsapp_bsuid_only_sender_keeps_phone_thread() {
    let platform = config(
        PlatformFamily::WhatsApp,
        &[("whatsappAppSecret", "wa-app-secret")],
    );
    let state = WhatsAppState::new();
    let signed = |body: &str| {
        headers(&[(
            "x-hub-signature-256",
            &whatsapp_hub_signature("wa-app-secret", body),
        )])
    };
    let wrap = |message: serde_json::Value, contacts: serde_json::Value| {
        json!({
            "object": "whatsapp_business_account",
            "entry": [{
                "changes": [{
                    "field": "messages",
                    "value": {
                        "metadata": { "phone_number_id": "123" },
                        "messages": [message],
                        "contacts": contacts
                    }
                }]
            }]
        })
        .to_string()
    };
    // Phone and BSUID seen together: canonical is the phone.
    let first = wrap(
        json!({
            "from": "336111",
            "from_user_id": "bsuid-1",
            "id": "wamid.a",
            "timestamp": "1700000000",
            "type": "text",
            "text": { "body": "one" }
        }),
        json!([{ "wa_id": "336111", "user_id": "bsuid-1" }]),
    );
    let decoded = run_with_whatsapp(&platform, &signed(&first), first.as_bytes(), &state).await;
    let message = first_message(&decoded);
    assert_eq!(message.from, "336111");
    assert_eq!(message.thread_id, "whatsapp:123:336111");

    // BSUID-only delivery later: same canonical and thread.
    let second = wrap(
        json!({
            "from_user_id": "bsuid-1",
            "id": "wamid.b",
            "timestamp": "1700000060",
            "type": "text",
            "text": { "body": "two" }
        }),
        json!([{ "user_id": "bsuid-1" }]),
    );
    let decoded = run_with_whatsapp(&platform, &signed(&second), second.as_bytes(), &state).await;
    let message = first_message(&decoded);
    assert_eq!(message.from, "336111");
    assert_eq!(message.thread_id, "whatsapp:123:336111");

    // A user_id_update rotation aliases the new BSUID onto
    // the same canonical user without emitting a message.
    let rotation = json!({
        "object": "whatsapp_business_account",
        "entry": [{
            "changes": [{
                "field": "user_id_update",
                "value": {
                    "metadata": { "phone_number_id": "123" },
                    "user_id_update": [{
                        "user_id": { "previous": "bsuid-1", "current": "bsuid-2" },
                        "wa_id": "336222"
                    }]
                }
            }]
        }]
    })
    .to_string();
    let decoded =
        run_with_whatsapp(&platform, &signed(&rotation), rotation.as_bytes(), &state).await;
    assert!(matches!(decoded, Decoded::Events(ref events) if events.is_empty()));

    let third = wrap(
        json!({
            "from_user_id": "bsuid-2",
            "id": "wamid.c",
            "timestamp": "1700000120",
            "type": "text",
            "text": { "body": "three" }
        }),
        json!([{ "user_id": "bsuid-2" }]),
    );
    let decoded = run_with_whatsapp(&platform, &signed(&third), third.as_bytes(), &state).await;
    let message = first_message(&decoded);
    assert_eq!(message.from, "336111");
    assert_eq!(message.thread_id, "whatsapp:123:336111");
}

#[tokio::test]
async fn sendblue_typing_false_is_acknowledged_only() {
    let platform = config(
        PlatformFamily::Sendblue,
        &[("sendblueSigningSecret", "sb-secret")],
    );
    let body = json!({
        "service": "imessage",
        "message_handle": "sb-handle-2",
        "content": "not a message",
        "is_typing": false,
        "from_number": "+15559876543",
        "to_number": "+15551234567"
    })
    .to_string();
    let hdrs = headers(&[("sb-signing-secret", "sb-secret")]);
    let decoded = run(&platform, &hdrs, body.as_bytes()).await;
    assert!(matches!(decoded, Decoded::Ignore));
}

#[tokio::test]
async fn linq_without_inbound_direction_is_ignored() {
    let secret = whsec_secret();
    let platform = config(
        PlatformFamily::Linq,
        &[
            ("linqSigningSecret", &secret),
            ("linqPhoneNumber", "+15551234567"),
        ],
    );
    let body = json!({
        "event_type": "message.received",
        "data": {
            "id": "m2",
            "chat": {
                "id": "c1",
                "is_group": false,
                "owner_handle": { "handle": "+15551234567" }
            },
            "sender_handle": { "handle": "+15559876543" },
            "parts": [{ "type": "text", "text": "no direction" }]
        }
    })
    .to_string();
    let hdrs = standard_webhook_headers(&secret, &body);
    let decoded = run(&platform, &hdrs, body.as_bytes()).await;
    assert!(matches!(decoded, Decoded::Ignore));
}
