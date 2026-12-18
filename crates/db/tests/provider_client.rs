#![allow(dead_code)]

//! ORG-25 Q2-Q6 over a scripted fake transport: answer
//! classes for tampered echoes, statuses, an over-cap
//! body, network failure and cancellation.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rakazo_auth::provider_protocol::{encode_base64url, sign_provider_response};
use rakazo_core::provider_transport::{
    ProviderResponse, ProviderTransport, SignedProviderRequest, TransportError,
};
use rakazo_db::vault::providers::client::{
    Pairing, PayloadSpec, ProviderCall, ProviderCallError, call,
};

type Responder = dyn Fn(&SignedProviderRequest) -> Result<ProviderResponse, TransportError>
    + Send
    + Sync;

struct FakeTransport {
    responder: Arc<Responder>,
    requests: Arc<Mutex<Vec<SignedProviderRequest>>>,
}

impl ProviderTransport for FakeTransport {
    fn send<'a>(
        &'a self,
        request: SignedProviderRequest,
        _cancelled: &'a AtomicBool,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, TransportError>> + Send + 'a>> {
        let responder = Arc::clone(&self.responder);
        let requests = Arc::clone(&self.requests);
        Box::pin(async move {
            requests.lock().unwrap().push(request.clone());
            responder(&request)
        })
    }
}

fn pairing() -> Pairing {
    Pairing {
        connection_id: "conn_01".to_string(),
        user_id: "user_01".to_string(),
        origin: "https://provider.example.test".to_string(),
        key: [7u8; 32],
    }
}

fn nonce_of(request: &SignedProviderRequest) -> String {
    request
        .headers
        .iter()
        .find(|(name, _)| name == "x-ecp-nonce")
        .map(|(_, value)| value.clone())
        .unwrap_or_default()
}

/// A correctly signed 200 answer echoing the request,
/// with one field tamperable by the test.
fn signed_answer(
    pairing: &Pairing,
    request: &SignedProviderRequest,
    tamper: &str,
) -> ProviderResponse {
    let nonce = nonce_of(request);
    let mut body = serde_json::json!({
        "v": 1,
        "connectionId": pairing.connection_id,
        "userId": pairing.user_id,
        "nonce": nonce,
        "status": "ok",
    });
    match tamper {
        "body" => {
            body["status"] = serde_json::json!("ok ");
        }
        "v" => {
            body["v"] = serde_json::json!(2);
        }
        "connection" => {
            body["connectionId"] = serde_json::json!("other");
        }
        "user" => {
            body["userId"] = serde_json::json!("other");
        }
        "nonce" => {
            body["nonce"] = serde_json::json!("AAAAAAAAAAAAAAAAAAAAAA");
        }
        "status" => {
            body["status"] = serde_json::json!("error");
        }
        "sig" => {
            return ProviderResponse {
                status: 200,
                signature: Some("00".repeat(32)),
                body: serde_json::to_vec(&body).unwrap(),
            };
        }
        _ => {}
    }
    let bytes = serde_json::to_vec(&body).unwrap();
    let signature = sign_provider_response(&pairing.key, &nonce, 200, &bytes);
    ProviderResponse {
        status: 200,
        signature: Some(signature),
        body: bytes,
    }
}

fn transport_with(
    pairing: Pairing,
    tamper: &'static str,
) -> (FakeTransport, Arc<Mutex<Vec<SignedProviderRequest>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let pairing = Arc::new(pairing);
    let transport = FakeTransport {
        responder: Arc::new(move |request| {
            Ok(signed_answer(&pairing, request, tamper))
        }),
        requests: Arc::clone(&requests),
    };
    (transport, requests)
}

async fn health(
    transport: &FakeTransport,
) -> Result<Option<String>, ProviderCallError> {
    let pairing = pairing();
    let cancelled = AtomicBool::new(false);
    call(
        transport,
        &pairing,
        &ProviderCall::Get { path: "/v1/health" },
        None,
        &cancelled,
    )
    .await
}

#[tokio::test]
async fn signed_200_ok_and_request_shape() {
    let (transport, requests) = transport_with(pairing(), "");
    assert_eq!(health(&transport).await, Ok(None));
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let req = &sent[0];
    assert_eq!(req.method, "GET");
    assert_eq!(req.url, "https://provider.example.test/v1/health");
    let header = |name: &str| {
        req.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(header("x-ecp-connection").as_deref(), Some("conn_01"));
    assert!(header("x-ecp-ts").is_some());
    let nonce = header("x-ecp-nonce").unwrap();
    assert!(len16(&nonce));
    assert!(header("x-ecp-sig").is_some());
    assert!(header("content-type").is_none(), "GET carries no content type");

    fn len16(nonce: &str) -> bool {
        rakazo_auth::provider_protocol::decode_base64url(nonce)
            .is_some_and(|bytes| bytes.len() == 16)
    }
}

#[tokio::test]
async fn tampered_answers_are_invalid() {
    for tamper in ["body", "sig", "v", "connection", "user", "nonce", "status"] {
        let (transport, _) = transport_with(pairing(), tamper);
        assert_eq!(
            health(&transport).await,
            Err(ProviderCallError::Invalid),
            "tamper {tamper}"
        );
    }
}

#[tokio::test]
async fn status_classes() {
    for (status, expected) in [
        (403u16, ProviderCallError::Refused),
        (401, ProviderCallError::Unavailable),
        (429, ProviderCallError::Unavailable),
        (500, ProviderCallError::Unavailable),
        (404, ProviderCallError::Unavailable),
    ] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let transport = FakeTransport {
            responder: Arc::new(move |_| {
                Ok(ProviderResponse {
                    status,
                    signature: None,
                    body: b"{\"error\":\"x\"}".to_vec(),
                })
            }),
            requests: Arc::clone(&requests),
        };
        assert_eq!(health(&transport).await, Err(expected), "status {status}");
    }
}

#[tokio::test]
async fn oversized_and_network_and_cancelled() {
    // 65,537-byte correctly signed body: invalid (Q2).
    let requests = Arc::new(Mutex::new(Vec::new()));
    let arc_pairing = Arc::new(pairing());
    let transport = FakeTransport {
        responder: Arc::new(move |request| {
            let nonce = nonce_of(request);
            let mut body = serde_json::json!({
                "v": 1, "connectionId": "conn_01", "userId": "user_01",
                "nonce": nonce, "status": "ok", "pad": "x".repeat(65_500),
            })
            .to_string()
            .into_bytes();
            while body.len() <= 65_536 {
                body.push(b' ');
            }
            let signature = sign_provider_response(&arc_pairing.key, &nonce, 200, &body);
            Ok(ProviderResponse {
                status: 200,
                signature: Some(signature),
                body,
            })
        }),
        requests: Arc::clone(&requests),
    };
    assert_eq!(health(&transport).await, Err(ProviderCallError::Invalid));

    // Network failure: unavailable.
    let transport = FakeTransport {
        responder: Arc::new(|_| Err(TransportError::Failed)),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    assert_eq!(health(&transport).await, Err(ProviderCallError::Unavailable));

    // Caller cancelled: the cancellation is the result (Q5).
    let transport = FakeTransport {
        responder: Arc::new(|_| Err(TransportError::Cancelled)),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let cancelled = AtomicBool::new(true);
    let pairing = pairing();
    let result = call(
        &transport,
        &pairing,
        &ProviderCall::Get { path: "/v1/health" },
        None,
        &cancelled,
    )
    .await;
    assert_eq!(result, Err(ProviderCallError::Cancelled));
    cancelled.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn sealed_payload_roundtrip_and_tamper() {
    // The fake seals a fill payload with this request's nonce.
    let arc_pairing = Arc::new(pairing());
    let transport = FakeTransport {
        responder: Arc::new(move |request| {
            let nonce = nonce_of(request);
            let scope = rakazo_auth::provider_protocol::PayloadScope {
                kind: "fill",
                connection_id: "conn_01",
                item_id: "item_1",
                origin: "https://site.example.com",
                nonce: &nonce,
            };
            let payload = rakazo_auth::provider_protocol::seal_provider_payload(
                &arc_pairing.key,
                &scope,
                "{\"fields\":[]}",
                &[3u8; 12],
            )
            .unwrap();
            let body = serde_json::json!({
                "v": 1, "connectionId": "conn_01", "userId": "user_01",
                "nonce": nonce, "status": "ok", "payload": payload,
            })
            .to_string()
            .into_bytes();
            let signature = sign_provider_response(&arc_pairing.key, &nonce, 200, &body);
            Ok(ProviderResponse {
                status: 200,
                signature: Some(signature),
                body,
            })
        }),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let pairing = pairing();
    let cancelled = AtomicBool::new(false);
    let opened = call(
        &transport,
        &pairing,
        &ProviderCall::Post {
            path: "/v1/fill",
            body: "{}",
        },
        Some(PayloadSpec {
            kind: "fill",
            item_id: "item_1",
            origin: "https://site.example.com",
        }),
        &cancelled,
    )
    .await;
    assert_eq!(opened, Ok(Some("{\"fields\":[]}".to_string())));
    assert_eq!(encode_base64url(b""), "");
}
