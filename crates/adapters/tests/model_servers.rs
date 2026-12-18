//! MOD-2 acceptance: model-server addresses, lists, key checks, live
//! catalogs (E/K/L/V rules) against a local TCP server and a fake resolver.

#![allow(clippy::too_many_lines)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rakazo_adapters::models::allowlist::ProviderAllowlist;
use rakazo_adapters::models::catalog::{Catalog, CatalogAuthKind, CatalogEnv};
use rakazo_adapters::models::codex_catalog::{
    apply_codex_live_catalog, parse_codex_catalog, resolve_codex_default_model,
    CodexCatalogAccount, CodexCatalogCache, CodexCatalogModel,
};
use rakazo_adapters::models::endpoint::{
    check_addresses, check_url, require_https, ConnectionSetupError, EndpointPolicy,
};
use rakazo_adapters::models::endpoint_transport::ModelHttp;
use rakazo_adapters::models::key_check::{
    assert_header_safe_api_key, key_check_rejection, verify_catalog_provider_api_key,
};
use rakazo_adapters::models::live_cache::{CatalogFetch, LiveCatalogCache, LiveCatalogOptions};
use rakazo_adapters::models::live_catalog::{
    trusted_provider_models, CatalogSpaceAuth,
};
use rakazo_adapters::models::model_list::{
    list_model_details, list_models, listed_model_details, listed_model_pricing, ListInput,
};
use rakazo_adapters::models::registry::KeyCheck;
use rakazo_adapters::safe_http::ResolveHostname;
use rakazo_adapters::types::{AbortSignal, BoxFuture};
use rakazo_contracts::models::{ModelApiProtocol, MODEL_KEY_REJECTED_ERROR};

const SECRET: &str = "sk-test-secret-value-1234567890";

// ---------- fixtures ----------

#[derive(Clone, Default)]
struct FakeResolver {
    map: Arc<Mutex<HashMap<String, Vec<IpAddr>>>>,
    calls: Arc<AtomicUsize>,
}

impl FakeResolver {
    fn with(host: &str, ips: &[IpAddr]) -> FakeResolver {
        let resolver = FakeResolver::default();
        resolver
            .map
            .lock()
            .expect("lock")
            .insert(host.to_owned(), ips.to_vec());
        resolver
    }

    fn set(&self, host: &str, ips: &[IpAddr]) {
        self.map
            .lock()
            .expect("lock")
            .insert(host.to_owned(), ips.to_vec());
    }
}

impl ResolveHostname for FakeResolver {
    async fn resolve(&self, hostname: &str) -> io::Result<Vec<IpAddr>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let map = self.map.lock().expect("lock");
        map.get(hostname)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no fake route"))
    }
}

fn policy(allow_private: bool) -> EndpointPolicy {
    EndpointPolicy {
        allow_private,
        allow_public: true,
        private_hosts: HashSet::new(),
        loopback_host: None,
        preset_hosts: HashSet::new(),
    }
}

fn private_policy() -> EndpointPolicy {
    policy(true)
}

struct TestServer {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
}

async fn serve_queue(responses: Vec<String>) -> TestServer {
    serve_with_delay(responses, Duration::ZERO).await
}

async fn serve_with_delay(responses: Vec<String>, delay: Duration) -> TestServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let hits2 = hits.clone();
    let requests2 = requests.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let queue = queue.clone();
            let hits = hits2.clone();
            let requests = requests2.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buffer = vec![0u8; 8192];
                let mut request = String::new();
                loop {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            request.push_str(&String::from_utf8_lossy(&buffer[..n]));
                            if request.contains("\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                hits.fetch_add(1, Ordering::SeqCst);
                requests.lock().expect("lock").push(request);
                let response = queue
                    .lock()
                    .expect("lock")
                    .pop_front()
                    .unwrap_or_else(|| "HTTP/1.1 500 No Scripted Response\r\nContent-Length: 0\r\n\r\n".to_owned());
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    TestServer {
        addr,
        hits,
        requests,
    }
}

fn http_response(status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn base_url_for(server: &TestServer, host: &str) -> String {
    format!("http://{host}:{}/v1", server.addr.port())
}

fn resolver_for(_server: &TestServer, host: &str) -> FakeResolver {
    FakeResolver::with(host, &[IpAddr::V4(Ipv4Addr::LOCALHOST)])
}

fn list_input(base_url: &str) -> ListInput {
    ListInput {
        base_url: base_url.to_owned(),
        api_key: None,
        headers: None,
        api_protocol: None,
        catalog_probe: false,
    }
}

// ---------- 1. host table (E1-E3) ----------

#[test]
fn host_table() {
    let denied = policy(false);
    let allowed = policy(true);
    for raw in [
        "http://127.0.0.1:11434",
        "http://host.docker.internal",
        "http://box.local",
        "http://10.0.0.5",
    ] {
        let error = check_url(raw, &denied).expect_err("private refused without operator permission");
        assert_eq!(
            error.message(),
            "Private model endpoints need MCP_ALLOW_PRIVATE_ENDPOINT=true on the API and worker.",
            "{raw}"
        );
        assert!(check_url(raw, &allowed).is_ok(), "{raw} allowed with permission");
    }
    let normalized = check_url("http://127.0.0.1:11434", &allowed).expect("normalizes");
    assert_eq!(normalized.as_str(), "http://127.0.0.1:11434/v1");

    let mut listed = policy(false);
    listed.private_hosts.insert("nas.lan".to_owned());
    let error = check_url("http://nas.lan", &listed).expect_err("listed host is private");
    assert!(error.message().contains("MCP_ALLOW_PRIVATE_ENDPOINT"));
    assert!(check_url("http://nas.lan", &denied).is_ok(), "unlisted name is public");

    for raw in ["http://169.254.1.1", "http://metadata.google.internal", "http://169.254.169.254"] {
        let error = check_url(raw, &allowed).expect_err("blocked host refused even with permission");
        assert_eq!(error.message(), "Base URL targets a blocked metadata or link-local host", "{raw}");
    }

    let error = check_url("ftp://example.com", &allowed).expect_err("scheme refused");
    assert_eq!(error.message(), "Base URL must use http or https");
    let error = check_url("http://user:pass@example.com", &allowed).expect_err("credentials refused");
    assert_eq!(error.message(), "Base URL must not contain credentials");
}

// ---------- 2. public off (E4) ----------

#[test]
fn public_off_table() {
    let mut off = policy(false);
    off.allow_public = false;
    off.preset_hosts.insert("ollama.com".to_owned());

    let error = check_url("https://api.example.com", &off).expect_err("public refused");
    assert_eq!(error.message(), "Public model endpoints are disabled on this server.");
    assert!(check_url("https://ollama.com/v1", &off).is_ok(), "preset host exempt");
    assert!(check_url("https://ollama.com:444/v1", &off).is_err(), "preset with port refused");

    let allow = ProviderAllowlist::from_raw(Some("deepinfra"));
    let mut off = policy(false);
    off.allow_public = false;
    off.preset_hosts = rakazo_adapters::models::preset_hosts_for(&allow);
    assert!(check_url("https://ollama.com/v1", &off).is_err(), "preset leaves with the allow list");
    assert!(check_url("https://api.deepinfra.com/v1/openai", &off).is_ok());
}

// ---------- 3. https for keyed public endpoints (E5) ----------

#[test]
fn https_for_keyed_public() {
    let url = check_url("http://api.example.com", &policy(false)).expect("public http allowed keyless");
    let error = require_https(&url, true, false, &policy(false)).expect_err("key needs https");
    assert_eq!(
        error.message(),
        "OpenAI-compatible endpoints that send an API key must use HTTPS. Use an https:// URL, or omit the API key on a private HTTP endpoint."
    );
    let error = require_https(&url, true, true, &policy(false)).expect_err("headers need https");
    assert_eq!(
        error.message(),
        "OpenAI-compatible endpoints that send an API key or custom headers must use HTTPS. Use an https:// URL, or omit the API key and custom headers on a private HTTP endpoint."
    );
    let local = check_url("http://127.0.0.1:11434", &private_policy()).expect("private ok");
    assert!(require_https(&local, true, false, &private_policy()).is_ok());
    assert!(require_https(&url, false, false, &policy(false)).is_ok());
}

// ---------- 4. resolved addresses (E7) ----------

#[test]
fn address_checks() {
    let public_ip: IpAddr = "93.184.216.34".parse().expect("ip");
    let private_ip: IpAddr = "10.0.0.9".parse().expect("ip");
    let metadata_ip: IpAddr = "169.254.169.254".parse().expect("ip");

    let public_url = reqwest::Url::parse("https://api.example.com/v1").expect("url");
    let error = check_addresses(&public_url, &[public_ip, private_ip], &policy(false))
        .expect_err("public name resolving private refused");
    assert_eq!(error.message(), "Public model server hostname resolved to a private address");

    let private_url = reqwest::Url::parse("http://box.local:9999/v1").expect("url");
    let error = check_addresses(&private_url, &[private_ip, public_ip], &private_policy())
        .expect_err("private name resolving public refused");
    assert_eq!(error.message(), "Local model server hostname resolved outside the private network");

    let error = check_addresses(&public_url, &[metadata_ip], &policy(false))
        .expect_err("metadata address refused");
    assert_eq!(error.message(), "Model server hostname resolved to a blocked metadata address");

    let error = check_addresses(&public_url, &[], &policy(false)).expect_err("no addresses refused");
    assert_eq!(error.message(), "Model server did not resolve to an address");

    assert!(check_addresses(&private_url, &[private_ip], &private_policy()).is_ok());
    assert!(check_addresses(&public_url, &[public_ip], &policy(false)).is_ok());
}

#[tokio::test]
async fn second_resolution_is_checked_again() {
    let server = serve_queue(vec![http_response(200, r#"{"data":[{"id":"a"}]}"#)]).await;
    let resolver = resolver_for(&server, "box.local");
    let http = ModelHttp::new(resolver.clone());
    let base = base_url_for(&server, "box.local");
    let ids = list_models(&http, &private_policy(), &list_input(&base))
        .await
        .expect("first list ok");
    assert_eq!(ids, ["a"]);
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);

    resolver.set("box.local", &["93.184.216.34".parse().expect("ip")]);
    let error = list_models(&http, &private_policy(), &list_input(&base))
        .await
        .expect_err("second resolution outside the private network refused");
    assert_eq!(error.message(), "Local model server hostname resolved outside the private network");
    assert_eq!(server.hits.load(Ordering::SeqCst), 1, "no connection opened");
}

// ---------- 5. redirects (E8) ----------

#[tokio::test]
async fn redirect_not_followed() {
    let server = serve_queue(vec![
        "HTTP/1.1 302 Found\r\nLocation: /evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
        http_response(200, r#"{"data":[{"id":"evil"}]}"#),
    ])
    .await;
    let http = ModelHttp::new(resolver_for(&server, "box.local"));
    let error = list_models(&http, &private_policy(), &list_input(&base_url_for(&server, "box.local")))
        .await
        .expect_err("redirect refused");
    assert_eq!(
        error.message(),
        "Model server redirects are not allowed. You can still Connect with an explicit model id."
    );
    assert_eq!(server.hits.load(Ordering::SeqCst), 1, "redirect target gets no request");
}

// ---------- 6. loopback host (E6) ----------

#[tokio::test]
async fn loopback_host_rewrite() {
    let server = serve_queue(vec![http_response(200, r#"{"data":[{"id":"a"}]}"#)]).await;
    let mut policy = private_policy();
    policy.loopback_host = Some("box.local".to_owned());
    policy.private_hosts.insert("box.local".to_owned());
    let http = ModelHttp::new(resolver_for(&server, "box.local"));
    let base = format!("http://127.0.0.1:{}/v1", server.addr.port());
    let ids = list_models(&http, &policy, &list_input(&base)).await.expect("rewritten host lists");
    assert_eq!(ids, ["a"]);
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);

    let server2 = serve_queue(vec![]).await;
    let mut policy = private_policy();
    policy.loopback_host = Some("metadata.google.internal".to_owned());
    let http = ModelHttp::new(resolver_for(&server2, "box.local"));
    let base = format!("http://127.0.0.1:{}/v1", server2.addr.port());
    let error = list_models(&http, &policy, &list_input(&base))
        .await
        .expect_err("rewritten host is checked too");
    assert_eq!(error.message(), "Base URL targets a blocked metadata or link-local host");
    assert_eq!(server2.hits.load(Ordering::SeqCst), 0);
}

// ---------- 7. list errors (L2-L4) ----------

async fn list_once(server: &TestServer) -> Result<Vec<String>, ConnectionSetupError> {
    let http = ModelHttp::new(resolver_for(server, "box.local"));
    list_models(&http, &private_policy(), &list_input(&base_url_for(server, "box.local"))).await
}

#[tokio::test]
async fn list_error_texts() {
    let server = serve_queue(vec![http_response(200, "not json")]).await;
    let error = list_once(&server).await.expect_err("invalid json");
    assert_eq!(error.message(), "Model server returned invalid JSON. You can still Connect with an explicit model id.");

    let server = serve_queue(vec![http_response(200, "{}")]).await;
    let error = list_once(&server).await.expect_err("no list");
    assert_eq!(error.message(), "Model server response did not include a models list. You can still Connect with an explicit model id.");

    let server = serve_queue(vec![http_response(500, "{}")]).await;
    let error = list_once(&server).await.expect_err("status");
    assert_eq!(error.message(), "Model server returned 500. You can still Connect with an explicit model id.");

    let many = (0..4001)
        .map(|i| format!(r#"{{"id":"m{i}"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let server = serve_queue(vec![http_response(200, &format!(r#"{{"data":[{many}]}}"#))]).await;
    let error = list_once(&server).await.expect_err("too many ids");
    assert_eq!(error.message(), "Model server returned too many or overly long model ids");

    let long_id = "x".repeat(257);
    let server = serve_queue(vec![http_response(200, &format!(r#"{{"data":[{{"id":"{long_id}"}}]}}"#))]).await;
    let error = list_once(&server).await.expect_err("id too long");
    assert_eq!(error.message(), "Model server returned too many or overly long model ids");

    let declared = "HTTP/1.1 200 X\r\nContent-Type: application/json\r\nContent-Length: 3000000\r\nConnection: close\r\n\r\n{}";
    let server = serve_queue(vec![declared.to_owned()]).await;
    let error = list_once(&server).await.expect_err("declared too large");
    assert_eq!(error.message(), "Model server response is too large. You can still Connect with an explicit model id.");
}

#[tokio::test]
async fn list_timeout_and_refused() {
    let server = serve_with_delay(
        vec![http_response(200, r#"{"data":[]}"#)],
        Duration::from_secs(8),
    )
    .await;
    let error = list_once(&server).await.expect_err("probe times out");
    assert_eq!(error.message(), "Model server probe timed out. You can still Connect with an explicit model id.");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let closed_port = listener.local_addr().expect("addr").port();
    drop(listener);
    let fake = TestServer {
        addr: SocketAddr::from(([127, 0, 0, 1], closed_port)),
        hits: Arc::new(AtomicUsize::new(0)),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let error = list_once(&fake).await.expect_err("refused connection");
    assert_eq!(error.message(), "Could not reach the model server. Check that it's running.");
}

// ---------- 8. pagination (L6) ----------

#[tokio::test]
async fn anthropic_pagination() {
    let server = serve_queue(vec![
        http_response(200, r#"{"data":[{"id":"a"}],"has_more":true,"last_id":"a"}"#),
        http_response(200, r#"{"data":[{"id":"b"}],"has_more":false,"last_id":null}"#),
    ])
    .await;
    let http = ModelHttp::new(resolver_for(&server, "box.local"));
    let mut input = list_input(&base_url_for(&server, "box.local"));
    input.api_protocol = Some(ModelApiProtocol::AnthropicMessages);
    let ids = list_models(&http, &private_policy(), &input).await.expect("pages join");
    assert_eq!(ids, ["a", "b"]);
    let requests = server.requests.lock().expect("lock").clone();
    assert!(requests[1].contains("after_id=a"), "second page carries the cursor: {}", requests[1]);

    let server = serve_queue(vec![
        http_response(200, r#"{"data":[{"id":"a"}],"has_more":true,"last_id":"a"}"#),
        http_response(200, r#"{"data":[{"id":"b"}],"has_more":true,"last_id":"a"}"#),
    ])
    .await;
    let http = ModelHttp::new(resolver_for(&server, "box.local"));
    let mut input = list_input(&base_url_for(&server, "box.local"));
    input.api_protocol = Some(ModelApiProtocol::AnthropicMessages);
    let error = list_models(&http, &private_policy(), &input)
        .await
        .expect_err("repeated cursor refused");
    assert_eq!(error.message(), "Model server returned invalid pagination. You can still Connect with an explicit model id.");

    let server = serve_queue(vec![
        http_response(200, r#"{"data":[{"id":"a"}],"has_more":true,"last_id":"a"}"#),
    ])
    .await;
    let http = ModelHttp::new(resolver_for(&server, "box.local"));
    let ids = list_models(&http, &private_policy(), &list_input(&base_url_for(&server, "box.local")))
        .await
        .expect("has_more ignored for other protocols");
    assert_eq!(ids, ["a"]);
}

// ---------- 9. details and pricing (L8, L9) ----------

#[tokio::test]
async fn listed_details_from_server() {
    let body = r#"{"data":[
        {"id":"big","max_input_tokens":1000,"max_tokens":5000,"capabilities":{"image_input":{"supported":true},"thinking":{"supported":false}}},
        {"id":"plain"}
    ]}"#;
    let server = serve_queue(vec![http_response(200, body)]).await;
    let http = ModelHttp::new(resolver_for(&server, "box.local"));
    let details = list_model_details(&http, &private_policy(), &list_input(&base_url_for(&server, "box.local")))
        .await
        .expect("details list");
    let big = details.get("big").expect("big has details");
    assert_eq!(big.context_window, Some(1000));
    assert_eq!(big.max_tokens, None, "output larger than the window is dropped");
    assert_eq!(big.images, Some(true));
    assert_eq!(big.reasoning, Some(false));
    assert!(!details.contains_key("plain"), "silent models stay out");
}

#[test]
fn listed_details_and_pricing_pure() {
    let anthropic_form = serde_json::json!({
        "id": "m1",
        "max_input_tokens": 200000,
        "max_output_tokens": 8192,
        "capabilities": {"image_input": {"supported": true}, "thinking": {"supported": true}},
    });
    let details = listed_model_details(&anthropic_form);
    assert_eq!(details.context_window, Some(200_000));
    assert_eq!(details.max_tokens, Some(8192));
    assert_eq!(details.images, Some(true));
    assert_eq!(details.reasoning, Some(true));

    let openrouter_form = serde_json::json!({
        "id": "m2",
        "context_length": 128000,
        "top_provider": {"max_completion_tokens": 4096},
        "architecture": {"input_modalities": ["text", "image"]},
        "supported_parameters": ["temperature", "reasoning"],
    });
    let details = listed_model_details(&openrouter_form);
    assert_eq!(details.context_window, Some(128_000));
    assert_eq!(details.max_tokens, Some(4096));
    assert_eq!(details.images, Some(true));
    assert_eq!(details.reasoning, Some(true));

    let out_of_range = serde_json::json!({
        "id": "m3",
        "context_window": 9999999999i64,
        "capabilities": {"image_input": {"supported": false}},
    });
    let details = listed_model_details(&out_of_range);
    assert_eq!(details.context_window, None);
    assert_eq!(details.max_tokens, None);
    assert_eq!(details.images, Some(false));

    let concentrate = serde_json::json!({
        "id": "c1",
        "providers": {
            "conc": {"pricing": [{"tokens": {
                "input": {"price": {"USD": 3.0}, "units": 1000000},
                "output": {"price": {"USD": 15.0}, "units": 1000000},
                "cache": {"read": {"price": {"USD": 0.3}, "units": 1000000}}
            }}]}
        }
    });
    let pricing = listed_model_pricing(&concentrate, None).expect("concentrate pricing");
    assert_eq!(pricing.input, 3.0);
    assert_eq!(pricing.output, 15.0);
    assert_eq!(pricing.cache_read, 0.3);

    let openrouter_pricing = serde_json::json!({
        "id": "o1",
        "pricing": {"prompt": "0.000003", "completion": "0.000015", "input_cache_read": "0.0000003"},
    });
    let pricing = listed_model_pricing(&openrouter_pricing, None).expect("openrouter pricing");
    assert!((pricing.input - 3.0).abs() < 1e-9);
    assert!((pricing.output - 15.0).abs() < 1e-9);
    assert!((pricing.cache_read - 0.3).abs() < 1e-9);
}

// ---------- 10. key checks (K1-K4) ----------

#[test]
fn key_check_table() {
    for check in [KeyCheck::OpenRouter, KeyCheck::DeepSeek] {
        assert_eq!(key_check_rejection(check, 200, b""), None);
        assert_eq!(key_check_rejection(check, 401, b""), Some(MODEL_KEY_REJECTED_ERROR.to_owned()));
        assert_eq!(key_check_rejection(check, 403, b""), Some(MODEL_KEY_REJECTED_ERROR.to_owned()));
        assert_eq!(key_check_rejection(check, 429, b""), None);
        assert_eq!(key_check_rejection(check, 500, b""), None);
    }
    let google_body = br#"{"error":{"details":[{"reason":"ACCESS_TOKEN_TYPE_UNSUPPORTED"}]}}"#;
    assert_eq!(
        key_check_rejection(KeyCheck::Google, 401, google_body),
        Some(rakazo_contracts::models::GOOGLE_KEY_AUTHENTICATION_ERROR.to_owned())
    );
    assert_eq!(
        key_check_rejection(KeyCheck::Google, 401, b"{}"),
        Some(MODEL_KEY_REJECTED_ERROR.to_owned())
    );
    let invalid_body = br#"{"error":{"details":[{"reason":"API_KEY_INVALID"}]}}"#;
    assert_eq!(
        key_check_rejection(KeyCheck::Google, 400, invalid_body),
        Some(MODEL_KEY_REJECTED_ERROR.to_owned())
    );
    assert_eq!(key_check_rejection(KeyCheck::Google, 400, b"{}"), None);
    assert_eq!(key_check_rejection(KeyCheck::Google, 429, b""), None);

    assert!(assert_header_safe_api_key("ok-key_123.~XYZ").is_ok());
    let error = assert_header_safe_api_key("has space").expect_err("space is unsafe");
    assert_eq!(error.message(), rakazo_contracts::models::MODEL_KEY_FORMAT_ERROR);
    assert!(assert_header_safe_api_key("").is_err());
}

#[tokio::test]
async fn key_check_skips_providers_without_one() {
    let resolver = FakeResolver::default();
    let http = ModelHttp::new(resolver);
    assert!(
        verify_catalog_provider_api_key(&http, &policy(false), "openai", "any-key", None)
            .await
            .is_ok()
    );
    assert!(
        verify_catalog_provider_api_key(&http, &policy(false), "anthropic", "any-key", None)
            .await
            .is_ok()
    );
    let error = verify_catalog_provider_api_key(&http, &policy(false), "openrouter", "bad key", None)
        .await
        .expect_err("unsafe key refused before any call");
    assert_eq!(error.message(), rakazo_contracts::models::MODEL_KEY_FORMAT_ERROR);
}

// ---------- 11. cache lifecycle (V2, V3) ----------

#[tokio::test]
async fn cache_lifecycle() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let clock_now = now.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut options = LiveCatalogOptions::new(
        Duration::from_secs(60),
        Duration::from_secs(10),
        Duration::from_millis(50),
        Duration::from_secs(5),
        Duration::from_secs(300),
        256,
    );
    options.now = Arc::new(move || clock_now.load(Ordering::SeqCst));
    let cache = Arc::new(LiveCatalogCache::<String>::new(options));
    let make_fetch = |calls: Arc<AtomicUsize>, fail: Arc<std::sync::atomic::AtomicBool>| {
        Arc::new(move |_signal: AbortSignal| {
            let calls = calls.clone();
            let fail = fail.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if fail.load(Ordering::SeqCst) {
                    CatalogFetch::Attempted(None)
                } else {
                    CatalogFetch::Attempted(Some(vec!["a".to_owned()]))
                }
            }) as rakazo_adapters::types::BoxFuture<'static, CatalogFetch<String>>
        }) as rakazo_adapters::models::CatalogFetchFn<String>
    };
    let fetch = make_fetch(calls.clone(), fail.clone());

    // wait=0 miss answers at once; the next read has the list.
    assert_eq!(cache.read("k", fetch.clone(), Some(Duration::ZERO)).await, None);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        cache.read("k", fetch.clone(), Some(Duration::ZERO)).await,
        Some(vec!["a".to_owned()])
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // A failed renewal keeps answering until the stale age.
    fail.store(true, Ordering::SeqCst);
    now.store(1_000_000 + 61_000, Ordering::SeqCst);
    assert_eq!(
        cache.read("k", fetch.clone(), Some(Duration::ZERO)).await,
        Some(vec!["a".to_owned()])
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    now.store(1_000_000 + 61_000 + 301_000, Ordering::SeqCst);
    assert_eq!(cache.read("k", fetch.clone(), Some(Duration::ZERO)).await, None);
}

// ---------- 12. quarter rule (V4) ----------

#[test]
fn quarter_rule() {
    let catalog = Catalog::load(&CatalogEnv::default()).expect("loads");
    let bundled: Vec<String> = catalog
        .entries(&ProviderAllowlist::unrestricted())
        .into_iter()
        .filter(|entry| entry.provider == "openrouter")
        .map(|entry| entry.id)
        .collect();
    let quarter = bundled.len().div_ceil(4);
    assert!(!trusted_provider_models(&catalog, "openrouter", &[]));
    assert!(!trusted_provider_models(&catalog, "openrouter", &bundled[..quarter - 1]));
    assert!(trusted_provider_models(&catalog, "openrouter", &bundled[..quarter]));
}

// ---------- 13/14. codex catalog (V5, V6, V8, V9) ----------

struct FakeAccount {
    expired_calls: Arc<AtomicUsize>,
}

impl CodexCatalogAccount for FakeAccount {
    fn account_id(&self) -> &str {
        "acct-1"
    }
    fn access_token<'a>(&'a self) -> BoxFuture<'a, Option<String>> {
        self.expired_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { None })
    }
}

fn codex_model(slug: &str) -> CodexCatalogModel {
    CodexCatalogModel {
        slug: slug.to_owned(),
        reasoning_efforts: vec!["low".to_owned()],
        context_window: None,
        supports_images: None,
        supports_fast_tier: false,
    }
}

#[test]
fn codex_parse_strict() {
    let good = serde_json::json!({"models": [
        {"slug": "gpt-x", "visibility": "list", "supported_in_api": true,
         "supported_reasoning_levels": [{"effort": "low"}], "context_window": 400000,
         "input_modalities": ["text", "image"], "additional_speed_tiers": ["fast"]},
        {"slug": "hidden", "visibility": "hide", "supported_in_api": true},
        {"slug": "noapi", "visibility": "list", "supported_in_api": false},
    ]});
    let parsed = parse_codex_catalog(&good).expect("parses");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].supports_images, Some(true));
    assert!(parsed[0].supports_fast_tier);

    let malformed = serde_json::json!({"models": [
        {"slug": "gpt-x", "visibility": "list", "supported_in_api": true},
        {"slug": "bad slug!", "visibility": "list", "supported_in_api": true},
    ]});
    assert_eq!(parse_codex_catalog(&malformed), None, "one malformed entry fails all");

    let missing_visibility = serde_json::json!({"models": [
        {"slug": "gpt-x", "supported_in_api": true},
    ]});
    assert_eq!(parse_codex_catalog(&missing_visibility), None);
}

#[tokio::test]
async fn codex_expired_token_attempts_nothing() {
    let calls = Arc::new(AtomicUsize::new(0));
    let account: Arc<dyn CodexCatalogAccount> = Arc::new(FakeAccount {
        expired_calls: calls.clone(),
    });
    let cache = CodexCatalogCache::new(Some(true));
    let read = cache.read("user-1", &account, Some(Duration::ZERO)).await;
    assert_eq!(read, None);
    // The zero-wait read returns before the spawned fetch runs; give it
    // a moment to consult the (expired) token.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "on_expired path consulted once");
}

#[test]
fn codex_spark_appears_when_listed() {
    let catalog = Catalog::load(&CatalogEnv::default()).expect("loads");
    let known = catalog
        .entries(&ProviderAllowlist::unrestricted())
        .into_iter()
        .find(|entry| entry.provider == "openai-codex")
        .expect("codex rows")
        .id;
    let mut auth = CatalogSpaceAuth::default();
    auth.by_provider
        .insert("openai-codex".to_owned(), CatalogAuthKind::Oauth);
    auth.secret_id_by_provider
        .insert("openai-codex".to_owned(), "secret-1".to_owned());
    let base = catalog.available_for(
        &ProviderAllowlist::unrestricted(),
        &auth.by_provider,
        &auth.by_model,
    );
    assert!(!base.iter().any(|entry| entry.id == "gpt-5.3-codex-spark"));
    let live: HashMap<String, Vec<CodexCatalogModel>> = [(
        "secret-1".to_owned(),
        vec![codex_model(&known), codex_model("gpt-5.3-codex-spark")],
    )]
    .into_iter()
    .collect();
    let merged = apply_codex_live_catalog(&catalog, &base, &auth, &live);
    assert!(
        merged.iter().any(|entry| entry.provider == "openai-codex" && entry.id == "gpt-5.3-codex-spark"),
        "spark appears when the account lists it"
    );
}

#[test]
fn codex_first_model_cases() {
    let catalog = Catalog::load(&CatalogEnv::default()).expect("loads");
    let codex_ids: Vec<String> = catalog
        .entries(&ProviderAllowlist::unrestricted())
        .into_iter()
        .filter(|entry| entry.provider == "openai-codex")
        .map(|entry| entry.id)
        .collect();
    let spark_free_known = codex_ids
        .iter()
        .find(|id| *id != "gpt-6.2-sol")
        .expect("a non-recommended codex id")
        .clone();
    let models = vec![
        codex_model(&spark_free_known),
        codex_model("gpt-6.2-sol"),
    ];

    // Wanted and listed wins.
    assert_eq!(
        resolve_codex_default_model(&catalog, Some(&spark_free_known), Some(&models)).as_deref(),
        Some(spark_free_known.as_str())
    );
    // Wanted not listed: the recommended listed model.
    assert_eq!(
        resolve_codex_default_model(&catalog, Some("gpt-unknown-9000"), Some(&models)).as_deref(),
        Some("gpt-6.2-sol")
    );
    // Neither wanted nor recommended listed: the first available.
    let models = vec![codex_model(&spark_free_known)];
    assert_eq!(
        resolve_codex_default_model(&catalog, Some("gpt-unknown-9000"), Some(&models)).as_deref(),
        Some(spark_free_known.as_str())
    );
    // No trusted list: the wanted model stands.
    assert_eq!(
        resolve_codex_default_model(&catalog, Some("gpt-unknown-9000"), None).as_deref(),
        Some("gpt-unknown-9000")
    );
}

// ---------- 15. no secret leaks ----------

#[tokio::test]
async fn errors_never_carry_the_key() {
    let server = serve_queue(vec![http_response(500, "{}")]).await;
    let http = ModelHttp::new(resolver_for(&server, "box.local"));
    let mut input = list_input(&base_url_for(&server, "box.local"));
    input.api_key = Some(SECRET.to_owned());
    let error = list_models(&http, &private_policy(), &input)
        .await
        .expect_err("server refuses");
    assert!(!error.message().contains(SECRET));
    assert!(!format!("{error:?}").contains(SECRET));
    assert!(!format!("{error}").contains(SECRET));
    // The key was sent (so the refusal is the server's), just never echoed.
    let requests = server.requests.lock().expect("lock").clone();
    assert!(requests[0].to_ascii_lowercase().contains("authorization"), "key reached the server");
    assert!(!requests[0].contains("127.0.0.1"), "request log sanity");
}
