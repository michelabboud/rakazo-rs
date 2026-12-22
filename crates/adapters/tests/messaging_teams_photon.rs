//! MSG-30 acceptance: Teams Bot Framework token rules
//! V2 (valid, expired past tolerance, wrong audience,
//! wrong key, unsigned, changed service URL, the SDK's
//! unchecked tenant claim), DM-only delivery (V1), the
//! inbound markdown budgets (V3), Photon webhook
//! signatures (V7), thread ids both ways (V6), named
//! projects (V4), the no-secret refusal (V8), and send
//! mapping (case 7): accepted, refused-for-good (Photon
//! pending its gRPC client), and transient failures.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::Sha256;

use rakazo_adapters::messaging_receive::photon::{
    decode_photon_thread_id, encode_photon_thread_id,
};
use rakazo_adapters::messaging_receive::teams::{TeamsState, decode_thread_id, encode_thread_id};
use rakazo_adapters::messaging_receive::{
    AlbumCollector, DecodeCtx, Decoded, Installation, NameLookup, PlatformConfig, PlatformFamily,
    Refused, SinkFailure, SlackInstallations, decode,
};
use rakazo_adapters::messaging_registry::MessagingRegistry;
use rakazo_adapters::messaging_rest::MessagingMountOptions;
use rakazo_adapters::messaging_send::http::{
    HttpFuture, MultipartRequest, PlatformHttp, RawRequest, RawResponse,
};
use rakazo_adapters::messaging_send::{PlatformSender, SendFile, SendRequest};
use rakazo_adapters::messaging_twa::MessagingInboundEvent;
use rakazo_adapters::object_storage::BoxFuture;
use rakazo_core::messaging_connections::{
    MessagingConnections, MessagingConnectionsFuture, MessagingInstallationRecord,
    MessagingInstallationSummary, ProviderConfigRecord,
};

const NOW: i64 = 1_700_000_000;
const APP_ID: &str = "app-1";
const SERVICE_URL: &str = "https://smba.trafficmanager.net/teams/";

// Two throwaway RSA keys generated for this suite only
// (PKCS8 DER, base64). The JWKS serves key 1's public
// half under kid "test-kid".
const KEY1_DER_B64: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCsQ8mlO3QBtQwFLCsamGfDXGJmA5ruqWG2E507bdp3voe3KYnJn5Q9hQjdM1oVMUOmevaG7LfrD2oFqaP2wGNXM+Mc3NRCib6RreHibtRKoyDT8WXREsyZbLyid3NIj/8i8OsWMBFdKiH4vTwmDxG5l/tOqFB+32KQGYF3Fd333puJNWl9od644KiN3Hi/mnOq11G5jl0mUTbgU6HHJbxHCqdjuIuBXWVjeRRqP03btruUwi4vOrMntOcQYmU9ACkH6/NescfgXOJYKpF3kftSaGmgr/oKNytmuI6znkt1mfmVBiTn3CMbBjQrMtoSSmpQlAbGQ0BWTj4MNUz4f9nVAgMBAAECggEALy0xYAr0LjOC4zfBZjsuz5XRbNa363x/wfmFKe1f00Ner460qX8GfgKc9tdFaGBhgopSUYkqpTlHc92NhdoSWqNfI1xm1QIcKpFQN07a3MXoC6Mkmylm1u2si2HjNJAa81q/RwhK+RS80P4iJtohpI42yMfXo6dRut0BU7etXmApEKSDvJXl3412uemvBiZfrdNAOxEeRagNd/1HZun4q1R4v2jP4XVrIWYGs03n/wBqagbPvv5G/jj588QVKGpKHqMMwCT7QuazUqFAacCRhE9dvK1mpRMJpbvUe5YBVBkWJ655vDWETVY2HpUGpws/BWuMXSAMyR6dbvE5oXVAUQKBgQDkk8p50no+ZmEszZ+QMDZeHcH2BIgqKG71UE3L2D26RG0YivjvhR1OXRn5pkf/r/ScraSYRx9s/WWd1qV7FV8AUfw4fEH/jVhhruMfVFxzt09CHIWVtC84D9jqLNCdSpysCuKh2/og6I6Pf8drIL/GvTb67rD2f9zOunj7jvsA9wKBgQDA7n3fZH+9OlEQ9IziZpPefc7stGCcN1xdD9dJ3RX/xD1OqbbGr6pt/dqf2lKLUc6m/4Re/sj5a8AxXdLsmdvjYJFB/8trVBLZMIuU5b+NlX6REKTlWzLuIu8D/FsL4I6WKHQqZ1nBzMME2dEHRqN8JFt6+Rz1cES5sfKCyE0UkwKBgFHp3L+3e/NswRpLPglwHauwwlel3B4vi0QCWT7Z6ZUc/HO1Key8KXpxxuM+gcLRjbmwSLIBmvN2A7qCt57aU8dLmjWr4gLw5mFrSR1rIA6f/JlWm1DA18MherzA/qm/mVHWPM2AhazRanVmd1Ke09sm59MZQvWzcK/tB3ovDSiVAoGBAK6DCzhWH3V6mnlLu2POhVJrWhCh2AF10gYbnhEh+hQv3YSZ3so5e1+ij26ofKGojdRgq8uBiyiRXndI9tEtGsjBQKMCTW33zlTGpHs6ldnrr2BoPb94jsj4sFpamcBUjqUkUm9IrNev73cjzv9V1eskt9q0Go2nz4Jog4PoylAhAoGASEBEwxCoCbDH8j2TEAUQpARE9zZsZ/Wtq5XfXqo7wNCpa+b8ob82l/tZdPWA6qx6K3uyv8D7fBaqQ9xLZEhMJCG44HHHWVlicUIu0y5FvwesIoLS+yS6op5DivbUNwyhzS8ohUSw3z38kqokwLIgZzCbqN+dSP573IYdj2qjHWc=";
const KEY2_DER_B64: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDW/tvLEfCU8zMToTESdhCRBHgYGa/SZ7b7qS+F08VryFh6aPCoSES2ZsNyTvsZfjdWO+zPNBmsULq5cjDlL3BvESB439v4AkhGFwZodCplTinTVZuqZ1et8lp0yZh6/f8uaIiJ/QQ8hDcw0nT3fg8cYTyBuqsVYTsCuLLiX80yFNYxUll+7UBIbVYHwVf5JBD6d4DnjfIfFd0a/6oc937VT0C/CRtNkVpRm42tK/LUVlVoQK9f/syAAF9PmydFNFT8j0V/AO+CynWCLORR06ceKVdEV8F1/1StZkH2sBYxwZRsnXCIN6V2NUSQDklafPRTzK0yNeL3U1g64P4zuKBFAgMBAAECggEANYxGrB5swHyOVS5JraJwX94wFziWnR4t6iJqbrefLUg6GUr33cIaMyAHP/pB+kiAed71DWqZllyJFVVGrl6Rb2hhoRmIjQ3seGCVvQBp6s98BWIGInwYz39UXlAzxTZsD2AD2fKF0pjPsj5I2bexBc2GJ32ZzPppmzTrgQyBbB5lmW5uK5QDRHqCdFE8+km23oomIs6uTuKOCZuFMI7jSxuRIQRvtP96+mabWlLbAfmlM7qtVM9nG/tllSlfpWdS0ObKlgn50Ay+4Hnpoevd5tflWdDEFTMMuy4WIpk3828LjNvfRT1y0Im/SUvy1J6t896uXtbjj2/PI3/0FMHTBQKBgQDquZSRzyT3hoZODKwX3RKhtMQimOgL12cuY++njhXkzoWyLeDif/1LRmOR6yMg/xynT+kUGdYGBe0OzhYiZWXPhDSn46wFWLWwN+MGocC5HX41ek5kKaZTmbn6yePl8mtjTwduTttmqXQ9h9inG1JcgLYL4wgnDtbROX+VfvoStwKBgQDqe307wmFHMnMx16y7T2OU8JYrxqkEyn/qc1k9Km2MAXEFO+y5Mjc6qURId2zf30inqLWwtKMjbSDzPmU3VMokavNpSiVJXLbMA8+Ip7DxUPx+j502n5/Y4HAsoMFLqtyxYDfT8Mw1S7/Slgvh8ZqgUPwXDVHszcmaKmgkzS444wKBgQClJG5X69KJaBdEAHxvybVbGhBIeyX/dsx8gglR7JCQy5Ca3NZ05TGzbVGOj03G4FYrjPhikQ7YbADuQqamCosH5m8ZlAAqPtCNq7RJrTIny41JWMSgigEgnm6P+M0jslxFoYuL22VXpG9I/zO51moq9M+gK1pICJOw3nBaIN0WnwKBgQCcrLK7EWCKgA00ipWh+qPhSvgse+tHhj7+WuCP3B+iYvwvsSC1hfYdPiif+xxGYh1b2YC9d5ViAHL51QEwfXkr6EKIYcCUSlzh6NHsz4+NTr3HmxJDA1l9Qknxp+BAPQSFiHMFLGpmWhzsCtIZwKO+5x3qET5iagaA+kDoBikSXQKBgASdyJ4B9WLkxWT7jU5DeEsQBRXrr6gDC3IYfQE/GqCVw9VeudAc9yQ6Wj/PKsyG0hpf3MBJHCIy6NttaSW7hLDOsxQRv851T2ys/VYgZUEKeU0YeTN6BxuC8YFzRlHpl5kLA+HW00uOhIxbb/zP/aHC//meuMmLmFz3o+2y46oM";
const KID_N: &str = "rEPJpTt0AbUMBSwrGphnw1xiZgOa7qlhthOdO23ad76HtymJyZ-UPYUI3TNaFTFDpnr2huy36w9qBamj9sBjVzPjHNzUQom-ka3h4m7USqMg0_Fl0RLMmWy8ondzSI__IvDrFjARXSoh-L08Jg8RuZf7TqhQft9ikBmBdxXd996biTVpfaHeuOCojdx4v5pzqtdRuY5dJlE24FOhxyW8RwqnY7iLgV1lY3kUaj9N27a7lMIuLzqzJ7TnEGJlPQApB-vzXrHH4FziWCqRd5H7UmhpoK_6CjcrZriOs55LdZn5lQYk59wjGwY0KzLaEkpqUJQGxkNAVk4-DDVM-H_Z1Q";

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

/// Serves the test JWKS on a loopback port; returns its URL.
fn serve_jwks() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind jwks");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 4096];
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.read(&mut buf);
            let body = format!(
                "{{\"keys\":[{{\"kty\":\"RSA\",\"kid\":\"test-kid\",\"use\":\"sig\",\"alg\":\"RS256\",\"n\":\"{KID_N}\",\"e\":\"AQAB\"}}]}}"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://127.0.0.1:{port}/keys")
}

fn sign_jwt(der_b64: &str, header: &Value, claims: &Value) -> String {
    let der = STANDARD.decode(der_b64).expect("key der");
    let key = ring::signature::RsaKeyPair::from_pkcs8(&der).expect("rsa key");
    let enc = |value: &Value| URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap());
    let signing_input = format!("{}.{}", enc(header), enc(claims));
    let mut signature = vec![0u8; 256];
    key.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        signing_input.as_bytes(),
        &mut signature,
    )
    .expect("sign");
    format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(signature))
}

fn base_claims() -> Value {
    json!({
        "iss": "https://api.botframework.com",
        "aud": APP_ID,
        "exp": NOW + 3600,
        "serviceurl": "https://smba.trafficmanager.net/teams",
        "tid": "tenant-1",
        "sub": "bot-subject",
    })
}

fn header_json() -> Value {
    json!({ "alg": "RS256", "kid": "test-kid", "typ": "JWT" })
}

fn teams_activity(text: &str) -> Value {
    json!({
        "type": "message",
        "id": "act-1",
        "timestamp": "2024-01-01T10:00:00Z",
        "serviceUrl": SERVICE_URL,
        "from": { "id": "user-1", "name": "Ada Lovelace" },
        "conversation": { "id": "conv-1", "conversationType": "personal" },
        "text": text,
    })
}

fn teams_config(jwks_url: &str) -> PlatformConfig {
    PlatformConfig {
        provider: "teams".to_owned(),
        adapter_name: "teams".to_owned(),
        family: PlatformFamily::Teams,
        groups_enabled: false,
        workspace_mode: false,
        signing_secret: None,
        webhook_secret: None,
        bot_token: None,
        bot_username: None,
        bot_user_id: None,
        bot_id: None,
        options: [
            ("teamsAppId".to_owned(), APP_ID.to_owned()),
            ("teamsJwksUrl".to_owned(), jwks_url.to_owned()),
        ]
        .into_iter()
        .collect(),
    }
}

async fn teams_decode(config: &PlatformConfig, token: Option<&str>, body: &[u8]) -> Decoded {
    let albums = AlbumCollector::new();
    let installations = NoInstallations;
    let names = NoNames;
    let lark = rakazo_adapters::messaging_receive::lark::LarkState::new();
    let whatsapp = rakazo_adapters::messaging_receive::whatsapp::WhatsAppState::new();
    let teams = TeamsState::new();
    let mut ctx = DecodeCtx {
        albums: &albums,
        installations: &installations,
        names: &names,
        budget: Default::default(),
        lark: &lark,
        whatsapp: &whatsapp,
        teams: &teams,
    };
    let mut headers = BTreeMap::new();
    if let Some(token) = token {
        headers.insert("authorization".to_owned(), format!("Bearer {token}"));
    }
    decode(config, &headers, body, NOW, &mut ctx).await
}

fn refused(decoded: &Decoded) -> (u16, &str) {
    match decoded {
        Decoded::Refused(Refused { status, text }) => (*status, text),
        _other => panic!("expected refusal"),
    }
}

fn only_message(decoded: &Decoded) -> &rakazo_adapters::messaging_twa::MessagingInboundMessage {
    match decoded {
        Decoded::Events(events) => events.iter().find_map(|event| match event {
            MessagingInboundEvent::Message(message) => Some(message),
            MessagingInboundEvent::Status(_) => None,
        }),
        _other => panic!("expected one message event"),
    }
    .expect("one message event")
}

fn valid_token() -> String {
    sign_jwt(KEY1_DER_B64, &header_json(), &base_claims())
}

#[tokio::test]
async fn teams_valid_dm_message_delivers_with_thread_and_text_rules() {
    let jwks = serve_jwks();
    let config = teams_config(&jwks);
    let body = serde_json::to_vec(&teams_activity(
        "<at>Bot</at> hi <b>there</b> &amp; welcome<br>see <a href=\"https://example.com/x\">Example</a>",
    ))
    .unwrap();
    let decoded = teams_decode(&config, Some(&valid_token()), &body).await;
    let message = only_message(&decoded);
    assert_eq!(message.provider, "teams");
    assert_eq!(message.handle, "act-1");
    assert_eq!(message.from, "user-1");
    assert_eq!(message.from_label.as_deref(), Some("Ada Lovelace"));
    assert!(message.is_direct);
    assert_eq!(message.sent_at_secs, None);
    assert_eq!(message.attachments.len(), 0);
    assert_eq!(
        message.content,
        "@Bot hi there & welcomesee Example (https://example.com/x)"
    );
    let (conversation_id, service_url, kind) =
        decode_thread_id(&message.thread_id).expect("thread id decodes");
    assert_eq!(conversation_id, "conv-1");
    assert_eq!(service_url, SERVICE_URL);
    assert_eq!(kind, None);
}

#[tokio::test]
async fn teams_token_rules() {
    let jwks = serve_jwks();
    let config = teams_config(&jwks);
    let body = serde_json::to_vec(&teams_activity("hello")).unwrap();

    let decoded = teams_decode(&config, None, &body).await;
    assert_eq!(refused(&decoded), (401, "Invalid webhook"));

    let mut claims = base_claims();
    claims["exp"] = json!(NOW - 301);
    let token = sign_jwt(KEY1_DER_B64, &header_json(), &claims);
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(refused(&decoded), (401, "Invalid webhook"));

    let mut claims = base_claims();
    claims["exp"] = json!(NOW - 299);
    let token = sign_jwt(KEY1_DER_B64, &header_json(), &claims);
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(only_message(&decoded).content, "hello");

    let mut claims = base_claims();
    claims["aud"] = json!("someone-else");
    let token = sign_jwt(KEY1_DER_B64, &header_json(), &claims);
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(refused(&decoded), (401, "Invalid webhook"));

    let mut claims = base_claims();
    claims["aud"] = json!(format!("api://botid-{APP_ID}"));
    let token = sign_jwt(KEY1_DER_B64, &header_json(), &claims);
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(only_message(&decoded).content, "hello");

    let mut claims = base_claims();
    claims["aud"] = json!(["other", APP_ID]);
    let token = sign_jwt(KEY1_DER_B64, &header_json(), &claims);
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(only_message(&decoded).content, "hello");

    let mut claims = base_claims();
    claims["iss"] = json!("https://login.microsoftonline.com/tenant-1/v2.0");
    let token = sign_jwt(KEY1_DER_B64, &header_json(), &claims);
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(refused(&decoded), (401, "Invalid webhook"));

    let mut claims = base_claims();
    claims["tid"] = json!("tenant-2");
    let token = sign_jwt(KEY1_DER_B64, &header_json(), &claims);
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(only_message(&decoded).content, "hello");

    let token = sign_jwt(KEY2_DER_B64, &header_json(), &base_claims());
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(refused(&decoded), (401, "Invalid webhook"));

    let header = json!({ "alg": "RS256", "kid": "no-such-key", "typ": "JWT" });
    let token = sign_jwt(KEY1_DER_B64, &header, &base_claims());
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(refused(&decoded), (401, "Invalid webhook"));

    let header = json!({ "alg": "none", "kid": "test-kid" });
    let enc = |value: &Value| URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap());
    let unsigned = format!("{}.{}", enc(&header), enc(&base_claims()));
    let decoded = teams_decode(&config, Some(&unsigned), &body).await;
    assert_eq!(refused(&decoded), (401, "Invalid webhook"));
}

#[tokio::test]
async fn teams_service_url_claim_is_held_to_the_body() {
    let jwks = serve_jwks();
    let config = teams_config(&jwks);

    let mut claims = base_claims();
    claims["serviceurl"] = json!("https://evil.example.test/teams");
    let token = sign_jwt(KEY1_DER_B64, &header_json(), &claims);
    let body = serde_json::to_vec(&teams_activity("hello")).unwrap();
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(refused(&decoded), (401, "Invalid webhook"));

    let mut claims = base_claims();
    claims.as_object_mut().unwrap().remove("serviceurl");
    let token = sign_jwt(KEY1_DER_B64, &header_json(), &claims);
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(refused(&decoded), (401, "Invalid webhook"));

    let mut activity = teams_activity("hello");
    activity.as_object_mut().unwrap().remove("serviceUrl");
    let body = serde_json::to_vec(&activity).unwrap();
    let decoded = teams_decode(&config, Some(&token), &body).await;
    let message = only_message(&decoded);
    let (_, service_url, _) = decode_thread_id(&message.thread_id).expect("decodes");
    assert_eq!(service_url, "");
}

#[tokio::test]
async fn teams_group_channel_and_own_messages_drop() {
    let jwks = serve_jwks();
    let config = teams_config(&jwks);
    let token = valid_token();

    // Group chat (explicit type, legacy 19: id).
    let mut activity = teams_activity("hi all");
    activity["conversation"] =
        json!({ "id": "19:group-1@unq.gbl.spaces", "conversationType": "groupChat" });
    let body = serde_json::to_vec(&activity).unwrap();
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert!(matches!(decoded, Decoded::Ignore));

    // Channel post (team named, tacv2 id).
    let mut activity = teams_activity("hi channel");
    activity["conversation"] =
        json!({ "id": "19:chan-1@thread.tacv2", "conversationType": "channel" });
    activity["channelData"] = json!({ "team": { "id": "team-1" } });
    let body = serde_json::to_vec(&activity).unwrap();
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert!(matches!(decoded, Decoded::Ignore));

    // Legacy group shape: isGroup true without a team.
    let mut activity = teams_activity("hi group");
    activity["conversation"] = json!({ "id": "19:group-2@unq.gbl.spaces", "isGroup": true });
    let body = serde_json::to_vec(&activity).unwrap();
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert!(matches!(decoded, Decoded::Ignore));

    // The bot's own message (28:appId account id).
    let mut activity = teams_activity("my own echo");
    activity["from"] = json!({ "id": format!("28:{APP_ID}"), "name": "Bot" });
    let body = serde_json::to_vec(&activity).unwrap();
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert!(matches!(decoded, Decoded::Ignore));

    // Non-message activities are acknowledged and dropped.
    let mut activity = teams_activity("members changed");
    activity["type"] = json!("conversationUpdate");
    let body = serde_json::to_vec(&activity).unwrap();
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert!(matches!(decoded, Decoded::Ignore));

    // Explicit personal type on a 19: id still reads direct,
    // and the thread id carries the type suffix.
    let mut activity = teams_activity("direct despite prefix");
    activity["conversation"] = json!({ "id": "19:personal-1", "conversationType": "personal" });
    let body = serde_json::to_vec(&activity).unwrap();
    let decoded = teams_decode(&config, Some(&token), &body).await;
    let message = only_message(&decoded);
    assert!(message.is_direct);
    assert!(
        message.thread_id.ends_with(":personal"),
        "{}",
        message.thread_id
    );
    let (conversation_id, _, kind) = decode_thread_id(&message.thread_id).expect("decodes");
    assert_eq!(conversation_id, "19:personal-1");
    assert_eq!(kind.as_deref(), Some("personal"));
}

#[tokio::test]
async fn teams_attachments_map_and_filter() {
    let jwks = serve_jwks();
    let config = teams_config(&jwks);
    let mut activity = teams_activity("files attached");
    activity["attachments"] = json!([
        {
            "contentType": "application/vnd.microsoft.card.adaptive",
            "content": { "type": "AdaptiveCard" },
            "name": "card"
        },
        {
            "contentType": "text/html",
            "name": "page"
        },
        {
            "contentType": "application/vnd.microsoft.teams.file.download.info",
            "name": "report.pdf",
            "content": {
                "fileType": "pdf",
                "downloadUrl": "https://share.example.test/report.pdf"
            }
        },
        {
            "contentType": "image/png",
            "contentUrl": "https://smba.trafficmanager.net/teams/img-1",
            "name": "shot.png"
        },
        {
            "contentType": "application/octet-stream",
            "contentUrl": "https://smba.trafficmanager.net/teams/blob-1"
        }
    ]);
    let body = serde_json::to_vec(&activity).unwrap();
    let decoded = teams_decode(&config, Some(&valid_token()), &body).await;
    let message = only_message(&decoded);
    assert_eq!(
        message.media_url.as_deref(),
        Some("https://share.example.test/report.pdf")
    );
    assert_eq!(message.attachments.len(), 3);
    assert_eq!(message.attachments[0].name, "report.pdf");
    assert_eq!(message.attachments[0].mime_type, "application/pdf");
    assert_eq!(
        message.attachments[0].reference.as_deref(),
        Some("https://share.example.test/report.pdf")
    );
    assert_eq!(message.attachments[1].mime_type, "image/png");
    // No name: the classified type stands in (TS rule).
    assert_eq!(message.attachments[2].name, "file");
}

#[tokio::test]
async fn teams_text_budgets() {
    let jwks = serve_jwks();
    let config = teams_config(&jwks);
    let token = valid_token();

    // Past the per-webhook budget the raw HTML is kept.
    let raw = format!("<p>{}</p>", "x".repeat(8_050));
    let body = serde_json::to_vec(&teams_activity(&raw)).unwrap();
    let decoded = teams_decode(&config, Some(&token), &body).await;
    assert_eq!(only_message(&decoded).content, raw);

    // Past the converter budget the plain fallback (tags
    // stripped, entities decoded) is kept.
    let raw = format!("<p>hi</p>{}", "y".repeat(16_500));
    let body = serde_json::to_vec(&teams_activity(&raw)).unwrap();
    let decoded = teams_decode(&config, Some(&token), &body).await;
    let content = &only_message(&decoded).content;
    assert!(content.starts_with("hi\n"), "{}", &content[..20]);
    assert!(!content.contains('<'), "tags leaked past the fallthrough");
    assert_eq!(content.len(), 3 + 16_500);
}

#[test]
fn teams_thread_id_codec() {
    // Legacy shapes need no type suffix.
    let id = encode_thread_id("a1b2c3", SERVICE_URL, Some("personal"));
    assert_eq!(id.split(':').count(), 3);
    assert_eq!(
        decode_thread_id(&id),
        Some(("a1b2c3".to_owned(), SERVICE_URL.to_owned(), None))
    );
    let id = encode_thread_id("19:x@thread.tacv2", SERVICE_URL, Some("channel"));
    assert_eq!(id.split(':').count(), 3);
    let id = encode_thread_id("19:g@unq.gbl.spaces", SERVICE_URL, Some("groupChat"));
    assert_eq!(id.split(':').count(), 3);
    // Discordant shapes carry the suffix.
    let id = encode_thread_id("19:p1", SERVICE_URL, Some("personal"));
    assert_eq!(
        decode_thread_id(&id).unwrap().2.as_deref(),
        Some("personal")
    );
    let id = encode_thread_id("a1b2c3", SERVICE_URL, Some("channel"));
    assert_eq!(decode_thread_id(&id).unwrap().2.as_deref(), Some("channel"));
    // Invalid shapes are rejected.
    assert_eq!(decode_thread_id("teams:onlyone"), None);
    assert_eq!(decode_thread_id("slack:a:b"), None);
    assert_eq!(decode_thread_id("teams:a:b:bogus"), None);
}

// ---- Photon (V4-V8) ----

fn photon_config(provider: &str, secret: Option<&str>) -> PlatformConfig {
    let mut options = BTreeMap::new();
    if let Some(secret) = secret {
        options.insert("photonWebhookSecret".to_owned(), secret.to_owned());
    }
    PlatformConfig {
        provider: provider.to_owned(),
        adapter_name: "imessage".to_owned(),
        family: PlatformFamily::Photon,
        groups_enabled: false,
        workspace_mode: false,
        signing_secret: None,
        webhook_secret: None,
        bot_token: None,
        bot_username: None,
        bot_user_id: None,
        bot_id: None,
        options,
    }
}

fn photon_sign(secret: &str, timestamp: &str, body: &[u8]) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(format!("v0:{timestamp}:").as_bytes());
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    let mut hex = String::new();
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("v0={hex}")
}

fn photon_headers(secret: &str, timestamp: i64, body: &[u8]) -> BTreeMap<String, String> {
    let stamp = timestamp.to_string();
    [
        (
            "x-spectrum-signature".to_owned(),
            photon_sign(secret, &stamp, body),
        ),
        ("x-spectrum-timestamp".to_owned(), stamp),
        ("x-spectrum-event".to_owned(), "messages".to_owned()),
    ]
    .into_iter()
    .collect()
}

fn photon_payload() -> Value {
    json!({
        "event": "messages",
        "message": {
            "id": "m-1",
            "content": { "type": "text", "text": "héllo there" },
            "sender": { "id": "+15551230000" },
            "direction": "inbound",
            "timestamp": "2024-01-01T10:00:00.000Z"
        },
        "space": { "id": "iMessage;-;+15551230000", "phone": "+19998880000" }
    })
}

async fn photon_decode(
    config: &PlatformConfig,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> Decoded {
    let albums = AlbumCollector::new();
    let installations = NoInstallations;
    let names = NoNames;
    let lark = rakazo_adapters::messaging_receive::lark::LarkState::new();
    let whatsapp = rakazo_adapters::messaging_receive::whatsapp::WhatsAppState::new();
    let teams = TeamsState::new();
    let mut ctx = DecodeCtx {
        albums: &albums,
        installations: &installations,
        names: &names,
        budget: Default::default(),
        lark: &lark,
        whatsapp: &whatsapp,
        teams: &teams,
    };
    decode(config, headers, body, NOW, &mut ctx).await
}

#[tokio::test]
async fn photon_valid_webhook_delivers_direct_message() {
    let config = photon_config("photon", Some("whsec"));
    let body = serde_json::to_vec(&photon_payload()).unwrap();
    let decoded = photon_decode(&config, &photon_headers("whsec", NOW, &body), &body).await;
    let message = only_message(&decoded);
    assert_eq!(message.provider, "photon");
    assert_eq!(message.handle, "m-1");
    assert_eq!(
        message.thread_id,
        "photon:iMessage;-;+15551230000~+19998880000"
    );
    assert_eq!(message.from, "+15551230000");
    assert_eq!(message.from_label, None);
    assert!(message.is_direct);
    assert_eq!(message.content, "héllo there");
    assert_eq!(message.sent_at_secs, None);
    assert!(message.attachments.is_empty());
    assert_eq!(message.media_url, None);

    // A named project threads under its own provider.
    let config = photon_config("photon-pm", Some("whsec-pm"));
    let decoded = photon_decode(&config, &photon_headers("whsec-pm", NOW, &body), &body).await;
    let message = only_message(&decoded);
    assert_eq!(message.provider, "photon-pm");
    assert_eq!(
        message.thread_id,
        "photon-pm:iMessage;-;+15551230000~+19998880000"
    );
}

#[tokio::test]
async fn photon_signature_rules() {
    let config = photon_config("photon", Some("whsec"));
    let body = serde_json::to_vec(&photon_payload()).unwrap();

    // Changed body under a signature made for the original.
    let mut tampered = body.clone();
    let at = tampered.len() - 3;
    tampered[at] = b'X';
    let decoded = photon_decode(&config, &photon_headers("whsec", NOW, &body), &tampered).await;
    assert_eq!(refused(&decoded), (401, "bad signature"));

    // Missing signature headers.
    let decoded = photon_decode(&config, &BTreeMap::new(), &body).await;
    assert_eq!(refused(&decoded), (400, "missing signature headers"));

    // Stale beyond the five-minute window.
    let decoded = photon_decode(&config, &photon_headers("whsec", NOW - 301, &body), &body).await;
    assert_eq!(refused(&decoded), (400, "stale or invalid timestamp"));

    // Inside the window still verifies.
    let decoded = photon_decode(&config, &photon_headers("whsec", NOW - 299, &body), &body).await;
    assert_eq!(only_message(&decoded).handle, "m-1");

    // A non-messages event header answers 204 after verify.
    let mut headers = photon_headers("whsec", NOW, &body);
    headers.insert("x-spectrum-event".to_owned(), "typing".to_owned());
    let decoded = photon_decode(&config, &headers, &body).await;
    assert!(matches!(decoded, Decoded::NoContent));

    // Payloads that are not message events answer 204.
    let mut payload = photon_payload();
    payload["event"] = json!("message.updated");
    let other = serde_json::to_vec(&payload).unwrap();
    let decoded = photon_decode(&config, &photon_headers("whsec", NOW, &other), &other).await;
    assert!(matches!(decoded, Decoded::NoContent));

    let payload = json!({ "event": "messages" });
    let other = serde_json::to_vec(&payload).unwrap();
    let decoded = photon_decode(&config, &photon_headers("whsec", NOW, &other), &other).await;
    assert!(matches!(decoded, Decoded::NoContent));

    // Unparseable bodies fail after verification.
    let garbage = b"not json".to_vec();
    let decoded = photon_decode(&config, &photon_headers("whsec", NOW, &garbage), &garbage).await;
    assert_eq!(refused(&decoded), (400, "Invalid JSON body"));
}

#[tokio::test]
async fn photon_drops_and_content_shapes() {
    let config = photon_config("photon", Some("whsec"));
    let run = |payload: Value| {
        let config = config.clone();
        async move {
            let body = serde_json::to_vec(&payload).unwrap();
            photon_decode(&config, &photon_headers("whsec", NOW, &body), &body).await
        }
    };

    // Outbound echoes drop.
    let mut payload = photon_payload();
    payload["message"]["direction"] = json!("outbound");
    assert!(matches!(run(payload).await, Decoded::Ignore));

    // Reactions are not messages.
    let mut payload = photon_payload();
    payload["message"]["content"] = json!({
        "type": "reaction",
        "emoji": "❤️",
        "target": { "id": "m-0" }
    });
    assert!(matches!(run(payload).await, Decoded::Ignore));

    // Membership and typing notices drop.
    let mut payload = photon_payload();
    payload["message"]["content"] = json!({ "type": "typing" });
    assert!(matches!(run(payload).await, Decoded::Ignore));

    // Group-space guids are not direct: dropped (V5).
    let mut payload = photon_payload();
    payload["space"]["id"] = json!("chat987654321");
    assert!(matches!(run(payload).await, Decoded::Ignore));

    // Grouped content joins its text parts.
    let mut payload = photon_payload();
    payload["message"]["content"] = json!({
        "type": "group",
        "items": [
            { "content": { "type": "text", "text": "first" } },
            { "content": { "type": "text", "text": "second" } }
        ]
    });
    let decoded = run(payload).await;
    assert_eq!(only_message(&decoded).content, "first\nsecond");

    // Reply content unwraps to the replied text.
    let mut payload = photon_payload();
    payload["message"]["content"] = json!({
        "type": "reply",
        "content": { "type": "text", "text": "quoted" }
    });
    let decoded = run(payload).await;
    assert_eq!(only_message(&decoded).content, "quoted");

    // Webhook files carry no bytes: the message arrives
    // text-only with no inbound attachments (TS rule).
    let mut payload = photon_payload();
    payload["message"]["content"] = json!({
        "type": "attachment",
        "name": "photo.png",
        "mimeType": "image/png",
        "size": 1234
    });
    let decoded = run(payload).await;
    let message = only_message(&decoded);
    assert_eq!(message.content, "");
    assert!(message.attachments.is_empty());
    assert_eq!(message.media_url, None);
}

#[tokio::test]
async fn photon_without_webhook_secret_refuses() {
    let config = photon_config("photon", None);
    let body = serde_json::to_vec(&photon_payload()).unwrap();
    let decoded = photon_decode(&config, &BTreeMap::new(), &body).await;
    assert_eq!(
        refused(&decoded),
        (
            500,
            "Webhook verification not configured (set IMESSAGE_WEBHOOK_SECRET or supply webhookVerifier)"
        )
    );
}

#[test]
fn photon_thread_id_codec() {
    assert_eq!(
        encode_photon_thread_id("iMessage;-;+1555", None),
        "imessage:iMessage;-;+1555"
    );
    assert_eq!(
        encode_photon_thread_id("iMessage;-;+1555", Some("+1999")),
        "imessage:iMessage;-;+1555~+1999"
    );
    assert_eq!(
        decode_photon_thread_id("imessage:iMessage;-;+1555~+1999"),
        Some(("iMessage;-;+1555".to_owned(), Some("+1999".to_owned())))
    );
    assert_eq!(
        decode_photon_thread_id("imessage:chat1"),
        Some(("chat1".to_owned(), None))
    );
    assert_eq!(decode_photon_thread_id("photon:chat1"), None);
    assert_eq!(decode_photon_thread_id("imessage:"), None);
    assert_eq!(decode_photon_thread_id("imessage:~+1999"), None);
}

// ---- Sends (acceptance 7) ----

#[derive(Debug, Clone)]
struct Recorded {
    kind: &'static str,
    url: String,
    headers: Vec<(String, String)>,
    body: Value,
    raw_body: String,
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
        spec: &'a rakazo_adapters::messaging_rest::RequestSpec,
        _timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        self.calls.lock().unwrap().push(Recorded {
            kind: "spec",
            url: spec.url.clone(),
            headers: spec.headers.clone(),
            body: spec.body.clone(),
            raw_body: String::new(),
        });
        Box::pin(async move { self.next() })
    }

    fn execute_multipart<'a>(
        &'a self,
        _request: &'a MultipartRequest,
        _timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        Box::pin(async move { self.next() })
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
            body: Value::Null,
            raw_body: String::from_utf8_lossy(&request.body).into_owned(),
        });
        Box::pin(async move { self.next() })
    }
}

struct FakeStore;

impl MessagingConnections for FakeStore {
    fn provider_config<'a>(
        &'a self,
        _provider: &'a str,
    ) -> MessagingConnectionsFuture<'a, Option<ProviderConfigRecord>> {
        Box::pin(async { Ok(None) })
    }

    fn installation_by_id<'a>(
        &'a self,
        _id: &'a str,
        _provider: &'a str,
        _space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>> {
        Box::pin(async { Ok(None) })
    }

    fn installation_by_workspace<'a>(
        &'a self,
        _provider: &'a str,
        _workspace_id: &'a str,
        _space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>> {
        Box::pin(async { Ok(None) })
    }

    fn installations<'a>(
        &'a self,
        _provider: &'a str,
    ) -> MessagingConnectionsFuture<'a, Vec<MessagingInstallationSummary>> {
        Box::pin(async { Ok(Vec::new()) })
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

fn token_resp() -> Result<RawResponse, String> {
    resp(
        200,
        json!({ "access_token": "tok-1", "expires_in": 3600, "token_type": "Bearer" }),
    )
}

fn teams_sender(http: Arc<RecordingHttp>, extra_env: &[(&str, &str)]) -> PlatformSender {
    let mut source: BTreeMap<String, String> = [
        ("TEAMS_APP_ID", APP_ID),
        ("TEAMS_APP_PASSWORD", "SENT-TEAMS-PASSWORD"),
        ("TEAMS_APP_TENANT_ID", "tenant-1"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    for (key, value) in extra_env {
        source.insert((*key).to_owned(), (*value).to_owned());
    }
    let options = MessagingMountOptions {
        teams_token_url: Some("https://token.example.test/oauth2/token".to_owned()),
        ..Default::default()
    };
    let registry = Arc::new(
        MessagingRegistry::new(
            &source,
            options,
            Arc::new(FakeStore) as Arc<dyn MessagingConnections>,
        )
        .unwrap(),
    );
    PlatformSender::new(registry, http)
}

fn teams_thread() -> String {
    encode_thread_id("conv-abc", SERVICE_URL, Some("personal"))
}

fn send_req<'a>(thread_id: &'a str, body: &'a str) -> SendRequest<'a> {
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
async fn teams_send_posts_token_then_markdown_activity_and_caches_token() {
    let http = RecordingHttp::new();
    http.push(token_resp());
    http.push(resp(200, json!({ "id": "act-9" })));
    http.push(resp(200, json!({ "id": "act-10" })));
    let sender = teams_sender(http.clone(), &[]);
    let thread = teams_thread();

    let sent = sender
        .send(&send_req(&thread, "héllo **team**"))
        .await
        .expect("send ok");
    assert_eq!(sent.handle, "act-9");

    let calls = http.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].kind, "raw");
    assert_eq!(calls[0].url, "https://token.example.test/oauth2/token");
    assert!(
        calls[0].raw_body.contains("grant_type=client_credentials"),
        "{}",
        calls[0].raw_body
    );
    assert!(calls[0].raw_body.contains("client_id=app-1"));
    assert!(
        calls[0]
            .raw_body
            .contains("scope=https%3A%2F%2Fapi.botframework.com%2F.default"),
        "{}",
        calls[0].raw_body
    );
    assert!(calls[0].headers.iter().any(|(name, value)| {
        name == "content-type" && value == "application/x-www-form-urlencoded"
    }));

    assert_eq!(calls[1].kind, "spec");
    assert_eq!(
        calls[1].url,
        "https://smba.trafficmanager.net/teams/v3/conversations/conv-abc/activities"
    );
    assert!(
        calls[1]
            .headers
            .iter()
            .any(|(name, value)| name == "authorization" && value == "Bearer tok-1")
    );
    assert_eq!(
        calls[1].body,
        json!({
            "type": "message",
            "text": "héllo **team**",
            "textFormat": "markdown",
            "from": { "id": "app-1", "role": "bot" },
            "conversation": { "id": "conv-abc" }
        })
    );

    // The token is cached: a second send goes straight to
    // the activity endpoint.
    let sent = sender
        .send(&send_req(&thread, "again"))
        .await
        .expect("send ok");
    assert_eq!(sent.handle, "act-10");
    let calls = http.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].kind, "spec");
}

#[tokio::test]
async fn teams_send_file_is_data_uri_attachment() {
    let http = RecordingHttp::new();
    http.push(token_resp());
    http.push(resp(200, json!({ "id": "act-file" })));
    let sender = teams_sender(http.clone(), &[]);
    let thread = teams_thread();
    let file = SendFile {
        name: "notes.txt".to_owned(),
        mime_type: "text/plain".to_owned(),
        data: b"hi".to_vec(),
    };
    let request = SendRequest {
        thread_id: &thread,
        body: "see attached",
        address: None,
        file: Some(&file),
        broadcast: false,
        space_id: None,
        idempotency_key: None,
    };
    let sent = sender.send(&request).await.expect("send ok");
    assert_eq!(sent.handle, "act-file");
    let calls = http.calls();
    assert_eq!(
        calls[1].body["attachments"],
        json!([{
            "contentType": "text/plain",
            "contentUrl": "data:text/plain;base64,aGk=",
            "name": "notes.txt"
        }])
    );
}

#[tokio::test]
async fn teams_typing_receipt_posts_typing_activity() {
    let http = RecordingHttp::new();
    http.push(token_resp());
    http.push(resp(200, json!({})));
    let sender = teams_sender(http.clone(), &[]);
    let thread = teams_thread();
    sender.acknowledge(&thread, "act-9", None).await;
    let calls = http.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].body["type"], json!("typing"));
    assert_eq!(calls[1].body["conversation"], json!({ "id": "conv-abc" }));
}

#[tokio::test]
async fn teams_open_direct_creates_conversation() {
    let http = RecordingHttp::new();
    http.push(token_resp());
    http.push(resp(200, json!({ "id": "conv-new" })));
    let sender = teams_sender(http.clone(), &[]);
    let thread = sender
        .open_direct_thread("teams", "user-9", None)
        .await
        .expect("open ok");
    let (conversation_id, service_url, kind) = decode_thread_id(&thread).expect("thread decodes");
    assert_eq!(conversation_id, "conv-new");
    assert_eq!(service_url, "https://smba.trafficmanager.net/teams");
    // Legacy non-19: ids read as direct without a suffix.
    assert_eq!(kind, None);
    let calls = http.calls();
    assert_eq!(
        calls[1].url,
        "https://smba.trafficmanager.net/teams/v3/conversations"
    );
    assert_eq!(calls[1].body["isGroup"], json!(false));
    assert_eq!(calls[1].body["tenantId"], json!("tenant-1"));
    assert_eq!(calls[1].body["members"][0]["id"], json!("user-9"));
    assert_eq!(calls[1].body["bot"]["id"], json!("app-1"));
}

#[tokio::test]
async fn teams_send_error_mapping() {
    let thread = teams_thread();

    // Token endpoint refusal: transient, no activity call,
    // and the app password never surfaces.
    let http = RecordingHttp::new();
    http.push(resp(500, json!({})));
    let sender = teams_sender(http.clone(), &[]);
    let error = sender.send(&send_req(&thread, "x")).await.unwrap_err();
    assert!(!error.permanent);
    assert!(!error.message.contains("SENT-TEAMS-PASSWORD"));
    assert_eq!(http.calls().len(), 1);

    // Activity refusals are all retryable in TS (no
    // permanent predicate): 401, 403, 404 transient;
    // 429 keeps its capped retry wait; 500 retries.
    for (status, retry_after_ms) in [
        (401u16, None),
        (403, None),
        (404, None),
        (500, None),
        (429, Some(120_000)),
    ] {
        let http = RecordingHttp::new();
        http.push(token_resp());
        if status == 429 {
            http.push(resp_retry(status, json!({}), 120));
        } else {
            http.push(resp(status, json!({})));
        }
        let sender = teams_sender(http, &[]);
        let error = sender.send(&send_req(&thread, "x")).await.unwrap_err();
        assert!(!error.permanent, "status {status} must retry");
        assert_eq!(error.retry_after_ms, retry_after_ms, "status {status}");
        assert!(!error.message.contains("SENT-TEAMS-PASSWORD"));
        assert!(!error.message.contains("tok-1"));
    }

    // A malformed thread id cannot be sent to.
    let http = RecordingHttp::new();
    let sender = teams_sender(http.clone(), &[]);
    let error = sender
        .send(&send_req("teams:garbage", "x"))
        .await
        .unwrap_err();
    assert_eq!(error.message, "invalid teams thread id");
    assert!(http.calls().is_empty());
}

#[tokio::test]
async fn photon_send_is_unavailable_without_exiting_requests() {
    let http = RecordingHttp::new();
    let sender = teams_sender(
        http.clone(),
        &[
            ("PHOTON_PROJECT_ID", "proj-1"),
            ("PHOTON_PROJECT_SECRET", "SENT-PHOTON-SECRET"),
            ("PHOTON_WEBHOOK_SECRET", "whsec"),
        ],
    );
    let error = sender
        .send(&send_req(
            "photon:iMessage;-;+15551230000~+19998880000",
            "hi",
        ))
        .await
        .unwrap_err();
    assert!(error.permanent);
    assert!(error.message.contains("gRPC"), "{}", error.message);
    assert!(!error.message.contains("SENT-PHOTON-SECRET"));
    assert!(http.calls().is_empty());

    let error = sender
        .open_direct_thread("photon", "+15551230000", None)
        .await
        .unwrap_err();
    assert!(error.permanent);
    assert!(http.calls().is_empty());
}
