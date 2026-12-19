//! TOOL-48 acceptance against a loopback fake Azure Blob
//! service plus token endpoints. The fake recomputes SharedKey
//! signatures from each received request; Entra kinds are driven
//! through the injected token/metadata bases. Test certificate
//! material is generated test-only RSA (openssl) at the end of
//! this file.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD},
};
use bytes::Bytes;
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use rakazo_adapters::object_storage::{
    ByteStream, EnvMap, ObjectStorage, StorageError,
    azure::{AzureAuth, AzureBlobObjectStorage, AzureConfig},
    create_object_storage,
    entra::{EntraAuthConfig, EntraTokenProvider, certificate_bundle, entra_auth_from_env},
    shared_key::SharedKeyCredential,
};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

type HmacSha256 = Hmac<Sha256>;

const ACCOUNT: &str = "testaccount";
const CONTAINER: &str = "test-container";

fn account_key_b64() -> String {
    B64.encode([7u8; 32])
}

#[derive(Default)]
struct FakeState {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    blocks: Mutex<HashMap<String, Vec<u8>>>,
    sig_failures: AtomicU64,
    token_requests: AtomicU64,
    blob_requests: AtomicU64,
    single_puts: AtomicU64,
    block_puts: AtomicU64,
    commits: AtomicU64,
    last_token_form: Mutex<String>,
    last_token_query: Mutex<String>,
    metadata_header_seen: Mutex<bool>,
    expires_in: Mutex<i64>,
    token_delay_ms: Mutex<u64>,
    token_status: Mutex<Option<u16>>,
    blob_always_status: Mutex<Option<u16>>,
    page_size: Mutex<usize>,
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn xml_values(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else { break };
        out.push(after[..end].to_owned());
        rest = &after[end + close.len()..];
    }
    out
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Recompute the SharedKey authorization from the received
/// request and compare. The account key is the test's.
fn verify_shared_key(
    method: &str,
    decoded_path: &str,
    raw_query: &str,
    headers: &[(String, String)],
) -> bool {
    let Some(authorization) = header(headers, "authorization") else {
        return false;
    };
    let Some(provided) = authorization.strip_prefix(&format!("SharedKey {ACCOUNT}:")) else {
        return false;
    };
    let mut xms: Vec<(String, String)> = headers
        .iter()
        .filter(|(name, _)| name.to_lowercase().starts_with("x-ms-"))
        .map(|(name, value)| (name.to_lowercase(), value.trim().to_owned()))
        .collect();
    xms.sort();
    let canonicalized_headers = xms
        .iter()
        .map(|(name, value)| format!("{name}:{value}\n"))
        .collect::<String>();
    let content_length = header(headers, "content-length").unwrap_or("");
    let content_type = header(headers, "content-type").unwrap_or("");
    let mut resource = format!("/{ACCOUNT}{decoded_path}");
    let mut pairs: Vec<(String, String)> = Vec::new();
    if !raw_query.is_empty() {
        for pair in raw_query.split('&') {
            match pair.split_once('=') {
                Some((k, v)) => pairs.push((percent_decode(k), percent_decode(v))),
                None => pairs.push((percent_decode(pair), String::new())),
            }
        }
    }
    pairs.sort();
    for (name, value) in pairs {
        resource.push_str(&format!("\n{name}:{value}"));
    }
    let string_to_sign = format!(
        "{method}\n\n\n{content_length}\n\n{content_type}\n\n\n\n\n\n{canonicalized_headers}{resource}"
    );
    let mut mac = HmacSha256::new_from_slice(&[7u8; 32]).expect("hmac key");
    mac.update(string_to_sign.as_bytes());
    B64.encode(mac.finalize().into_bytes()) == provided
}

async fn start_fake(state: Arc<FakeState>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => continue,
            };
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let _ = serve(&mut socket, state).await;
            });
        }
    });
    port
}

fn respond(status: u16, ctype: Option<&str>, payload: &[u8]) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    )
    .into_bytes();
    if let Some(ctype) = ctype {
        out.extend_from_slice(format!("Content-Type: {ctype}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(payload);
    out
}

async fn serve(socket: &mut tokio::net::TcpStream, state: Arc<FakeState>) -> std::io::Result<()> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 16384];
    let header_end = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        let n = socket.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = socket.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    let (raw_path, raw_query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (target.clone(), String::new()),
    };
    let decoded = percent_decode(&raw_path);
    let query_map: HashMap<String, String> = raw_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        })
        .collect();

    let out = handle(
        &state, &method, &decoded, &raw_query, &query_map, &headers, &body,
    )
    .await;
    socket.write_all(&out).await?;
    Ok(())
}

async fn handle(
    state: &Arc<FakeState>,
    method: &str,
    decoded: &str,
    raw_query: &str,
    query: &HashMap<String, String>,
    headers: &[(String, String)],
    body: &[u8],
) -> Vec<u8> {
    // Token endpoints.
    if decoded.ends_with("/oauth2/v2.0/token") && method == "POST" {
        state.token_requests.fetch_add(1, Ordering::SeqCst);
        *state.last_token_form.lock().unwrap() = String::from_utf8_lossy(body).into_owned();
        let delay = *state.token_delay_ms.lock().unwrap();
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if let Some(status) = *state.token_status.lock().unwrap() {
            return respond(status, Some("text/plain"), b"MARKER-SECRET-BODY");
        }
        let expires = *state.expires_in.lock().unwrap();
        let expires = if expires == 0 { 3600 } else { expires };
        let n = state.token_requests.load(Ordering::SeqCst);
        let payload = format!("{{\"access_token\":\"tok-{n}\",\"expires_in\":{expires}}}");
        return respond(200, Some("application/json"), payload.as_bytes());
    }
    if decoded.ends_with("/identity/oauth2/token") && method == "GET" {
        state.token_requests.fetch_add(1, Ordering::SeqCst);
        *state.last_token_query.lock().unwrap() = raw_query.to_owned();
        *state.metadata_header_seen.lock().unwrap() = header(headers, "metadata") == Some("true");
        if let Some(status) = *state.token_status.lock().unwrap() {
            return respond(status, Some("text/plain"), b"MARKER-SECRET-BODY");
        }
        let expires = *state.expires_in.lock().unwrap();
        let expires = if expires == 0 { 3600 } else { expires };
        let n = state.token_requests.load(Ordering::SeqCst);
        let payload = format!("{{\"access_token\":\"tok-{n}\",\"expires_in\":{expires}}}");
        return respond(200, Some("application/json"), payload.as_bytes());
    }

    // Blob service.
    state.blob_requests.fetch_add(1, Ordering::SeqCst);
    if let Some(status) = *state.blob_always_status.lock().unwrap() {
        return respond(status, Some("text/plain"), b"MARKER-SECRET-BODY");
    }
    let authorization = header(headers, "authorization").unwrap_or("");
    if authorization.starts_with("SharedKey ") {
        if !verify_shared_key(method, decoded, raw_query, headers) {
            state.sig_failures.fetch_add(1, Ordering::SeqCst);
            return respond(
                403,
                Some("application/xml"),
                b"<Error><Code>AuthenticationFailed</Code></Error>",
            );
        }
    } else if authorization.starts_with("Bearer ") {
        // Any issued token is accepted.
    } else {
        state.sig_failures.fetch_add(1, Ordering::SeqCst);
        return respond(
            403,
            Some("application/xml"),
            b"<Error><Code>AuthenticationFailed</Code></Error>",
        );
    }

    let stem = format!("/{CONTAINER}/");
    let blob_key = decoded.strip_prefix(&stem).unwrap_or("").to_owned();

    match method {
        "PUT" if query.get("comp").map(|s| s.as_str()) == Some("block") => {
            state.block_puts.fetch_add(1, Ordering::SeqCst);
            let block_id = query.get("blockid").cloned().unwrap_or_default();
            state
                .blocks
                .lock()
                .unwrap()
                .insert(format!("{blob_key}::{block_id}"), body.to_vec());
            respond(201, None, &[])
        }
        "PUT" if query.get("comp").map(|s| s.as_str()) == Some("blocklist") => {
            state.commits.fetch_add(1, Ordering::SeqCst);
            let xml = String::from_utf8_lossy(body);
            let mut assembled = Vec::new();
            for id in xml_values(&xml, "ID") {
                let id = id
                    .replace("&amp;", "&")
                    .replace("&lt;", "<")
                    .replace("&gt;", ">");
                if let Some(bytes) = state
                    .blocks
                    .lock()
                    .unwrap()
                    .get(&format!("{blob_key}::{id}"))
                {
                    assembled.extend_from_slice(bytes);
                }
            }
            state.objects.lock().unwrap().insert(blob_key, assembled);
            respond(201, None, &[])
        }
        "PUT" => {
            state.single_puts.fetch_add(1, Ordering::SeqCst);
            state
                .objects
                .lock()
                .unwrap()
                .insert(blob_key, body.to_vec());
            respond(201, None, &[])
        }
        "GET" if query.get("restype").map(|s| s.as_str()) == Some("container") => {
            list_blobs(state, query)
        }
        "GET" => match state.objects.lock().unwrap().get(&blob_key).cloned() {
            Some(bytes) => respond(200, None, &bytes),
            None => respond(
                404,
                Some("application/xml"),
                b"<Error><Code>BlobNotFound</Code></Error>",
            ),
        },
        "DELETE" => {
            state.objects.lock().unwrap().remove(&blob_key);
            respond(202, None, &[])
        }
        _ => respond(
            400,
            Some("application/xml"),
            b"<Error><Code>InvalidRequest</Code></Error>",
        ),
    }
}

fn list_blobs(state: &FakeState, query: &HashMap<String, String>) -> Vec<u8> {
    let prefix = query.get("prefix").cloned().unwrap_or_default();
    let marker = query.get("marker").cloned().unwrap_or_default();
    let page_size = *state.page_size.lock().unwrap();
    let page_size = if page_size == 0 {
        usize::MAX
    } else {
        page_size
    };
    let mut names: Vec<String> = state
        .objects
        .lock()
        .unwrap()
        .keys()
        .filter(|key| key.starts_with(&prefix) && key.as_str() > marker.as_str())
        .cloned()
        .collect();
    names.sort();
    let total = names.len();
    let page: Vec<String> = names.into_iter().take(page_size).collect();
    let truncated = page.len() < total;
    let next_marker = if truncated {
        page.last().cloned().unwrap_or_default()
    } else {
        String::new()
    };
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><EnumerationResults ServiceEndpoint=\"https://{ACCOUNT}.blob.core.windows.net\" ContainerName=\"{CONTAINER}\"><Prefix>{}</Prefix><Marker>{}</Marker><MaxResults>{}</MaxResults><IsTruncated>{}</IsTruncated><NextMarker>{}</NextMarker><Blobs>",
        xml_escape(&prefix),
        xml_escape(&marker),
        page_size.min(5000),
        truncated,
        xml_escape(&next_marker)
    );
    for name in &page {
        xml.push_str(&format!(
            "<Blob><Name>{}</Name><Properties><Last-Modified>Mon, 01 Jan 2024 00:00:00 GMT</Last-Modified><Content-Length>1</Content-Length></Properties></Blob>",
            xml_escape(name)
        ));
    }
    xml.push_str("</Blobs></EnumerationResults>");
    respond(200, Some("application/xml"), xml.as_bytes())
}

fn shared_key_client(port: u16, prefix: &str) -> AzureBlobObjectStorage {
    AzureBlobObjectStorage::with_idle_timeout(
        AzureConfig {
            container: CONTAINER.to_owned(),
            account: ACCOUNT.to_owned(),
            endpoint: Some(format!("http://127.0.0.1:{port}")),
            prefix: prefix.to_owned(),
            auth: AzureAuth::AccountKey(
                SharedKeyCredential::new(ACCOUNT, &account_key_b64()).unwrap(),
            ),
        },
        Duration::from_secs(30),
    )
}

fn bytes_stream(data: Vec<u8>) -> ByteStream {
    Box::pin(futures_util::stream::iter(vec![Ok(Bytes::from(data))]))
}

fn patterned_stream(total: u64) -> ByteStream {
    const CHUNK: u64 = 1024 * 1024;
    let stream = futures_util::stream::unfold(0u64, move |offset| async move {
        if offset >= total {
            return None;
        }
        let n = CHUNK.min(total - offset);
        Some((
            Ok(Bytes::from(vec![
                ((offset / CHUNK) % 251) as u8;
                n as usize
            ])),
            offset + n,
        ))
    });
    Box::pin(stream)
}

async fn collect(stream: ByteStream) -> Result<Vec<u8>, StorageError> {
    let mut out = Vec::new();
    let mut stream = stream;
    while let Some(item) = stream.next().await {
        out.extend_from_slice(&item?);
    }
    Ok(out)
}

#[tokio::test]
async fn shared_key_roundtrip_and_blocks() {
    let state = Arc::new(FakeState::default());
    let port = start_fake(Arc::clone(&state)).await;
    let client = shared_key_client(port, "pre/");

    client
        .put("dir/hello world.txt", bytes_stream(b"hello azure".to_vec()))
        .await
        .unwrap();
    assert_eq!(state.single_puts.load(Ordering::SeqCst), 1);
    let got = collect(client.get("dir/hello world.txt").await.unwrap())
        .await
        .unwrap();
    assert_eq!(got, b"hello azure");

    // Empty and exactly-one-part uploads stay single PUTs.
    client.put("empty", bytes_stream(Vec::new())).await.unwrap();
    client
        .put("exact", patterned_stream(16 * 1024 * 1024))
        .await
        .unwrap();
    assert_eq!(state.block_puts.load(Ordering::SeqCst), 0);
    assert_eq!(state.single_puts.load(Ordering::SeqCst), 3);

    // Above one part: sequential blocks + one commit.
    let total = 40 * 1024 * 1024u64;
    client.put("big", patterned_stream(total)).await.unwrap();
    assert_eq!(state.block_puts.load(Ordering::SeqCst), 3);
    assert_eq!(state.commits.load(Ordering::SeqCst), 1);
    let got = collect(client.get("big").await.unwrap()).await.unwrap();
    assert_eq!(got.len() as u64, total);
    let mut hasher = Sha256::new();
    let mut offset = 0u64;
    while offset < total {
        let n = (1024 * 1024u64).min(total - offset);
        hasher.update(vec![((offset / (1024 * 1024)) % 251) as u8; n as usize]);
        offset += n;
    }
    assert_eq!(
        Sha256::digest(&got).as_slice(),
        hasher.finalize().as_slice()
    );

    client.delete(&["big".to_owned()]).await.unwrap();
    let missing = client.get("big").await.err().expect("deleted blob");
    assert!(matches!(missing, StorageError::NotFound), "got {missing:?}");
    assert_eq!(
        state.sig_failures.load(Ordering::SeqCst),
        0,
        "every SharedKey signature verified by the fake"
    );
}

#[tokio::test]
async fn list_continuation_marker_paging() {
    let state = Arc::new(FakeState::default());
    *state.page_size.lock().unwrap() = 2;
    let port = start_fake(Arc::clone(&state)).await;
    {
        let mut objects = state.objects.lock().unwrap();
        for key in ["pre/a", "pre/b", "pre/c", "pre/d", "pre/e", "outside"] {
            objects.insert(key.to_owned(), b"x".to_vec());
        }
    }
    let client = shared_key_client(port, "pre/");
    let mut keys = Vec::new();
    let mut stream = client.list("");
    while let Some(item) = stream.next().await {
        keys.push(item.unwrap().key);
    }
    assert_eq!(keys, ["a", "b", "c", "d", "e"]);
    assert_eq!(state.sig_failures.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn outage_and_refused_signin() {
    let state = Arc::new(FakeState::default());
    let port = start_fake(Arc::clone(&state)).await;
    let client = shared_key_client(port, "");
    *state.blob_always_status.lock().unwrap() = Some(503);
    let started = std::time::Instant::now();
    let err = client
        .put("k", bytes_stream(b"x".to_vec()))
        .await
        .unwrap_err();
    assert!(matches!(err, StorageError::Unavailable), "got {err:?}");
    assert!(
        started.elapsed() >= Duration::from_millis(600),
        "growing pauses"
    );
    *state.blob_always_status.lock().unwrap() = None;

    // A wrong account key is refused at sign-in, without the body.
    let bad = AzureBlobObjectStorage::with_idle_timeout(
        AzureConfig {
            container: CONTAINER.to_owned(),
            account: ACCOUNT.to_owned(),
            endpoint: Some(format!("http://127.0.0.1:{port}")),
            prefix: String::new(),
            auth: AzureAuth::AccountKey(
                SharedKeyCredential::new(ACCOUNT, &B64.encode([9u8; 32])).unwrap(),
            ),
        },
        Duration::from_secs(10),
    );
    let err = bad.put("k", bytes_stream(b"x".to_vec())).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "Object storage sign-in was refused",
        "got {err:?}"
    );
    assert!(!err.to_string().contains("MARKER"));
}

const TENANT: &str = "test-tenant";
const CLIENT_ID: &str = "test-client";
const SECRET: &str = "test-secret-value";

fn env(pairs: &[(&str, &str)]) -> EnvMap {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn azure_env(extra: &[(&str, &str)]) -> EnvMap {
    let mut pairs = vec![
        ("OBJECT_STORAGE_PROTOCOL", "azure-blob"),
        ("OBJECT_STORAGE_BUCKET", CONTAINER),
        ("OBJECT_STORAGE_ACCESS_KEY_ID", ACCOUNT),
    ];
    pairs.extend_from_slice(extra);
    env(&pairs)
}

fn cert_bundle() -> String {
    format!(
        "{}{}",
        include_str!("azure_fixtures/certA.pem"),
        include_str!("azure_fixtures/keyA.pem")
    )
}

#[test]
fn settings_error_texts() {
    // Nothing configured stays unconfigured.
    assert!(create_object_storage(&env(&[])).unwrap().is_none());
    // Bucket without credentials names both missing settings.
    let err = AzureConfig::from_env(&env(&[
        ("OBJECT_STORAGE_PROTOCOL", "azure-blob"),
        ("OBJECT_STORAGE_BUCKET", CONTAINER),
    ]))
    .err()
    .expect("no credentials");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_ACCESS_KEY_ID and OBJECT_STORAGE_SECRET_ACCESS_KEY are required with OBJECT_STORAGE_BUCKET"
    );
    // A non-base64 account key fails at startup.
    let err = AzureConfig::from_env(&azure_env(&[(
        "OBJECT_STORAGE_SECRET_ACCESS_KEY",
        "not base64!!",
    )]))
    .err()
    .expect("bad key");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_SECRET_ACCESS_KEY must be a base64 account key"
    );
    // Entra missing pieces are named together.
    let err = entra_auth_from_env(&env(&[
        ("OBJECT_STORAGE_AUTH", "client-secret"),
        ("OBJECT_STORAGE_CLIENT_ID", CLIENT_ID),
    ]))
    .err()
    .expect("missing tenant and secret");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_AUTH=client-secret requires OBJECT_STORAGE_TENANT and OBJECT_STORAGE_SECRET_ACCESS_KEY"
    );
    // Entra without the account name.
    let err = AzureConfig::from_env(&env(&[
        ("OBJECT_STORAGE_PROTOCOL", "azure-blob"),
        ("OBJECT_STORAGE_BUCKET", CONTAINER),
        ("OBJECT_STORAGE_AUTH", "client-secret"),
        ("OBJECT_STORAGE_TENANT", TENANT),
        ("OBJECT_STORAGE_CLIENT_ID", CLIENT_ID),
        ("OBJECT_STORAGE_SECRET_ACCESS_KEY", SECRET),
    ]))
    .err()
    .expect("missing account name");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_ACCESS_KEY_ID (the storage account name) is required with OBJECT_STORAGE_BUCKET"
    );
    // Entra tokens only travel over TLS.
    let err = AzureConfig::from_env(&azure_env(&[
        ("OBJECT_STORAGE_AUTH", "client-secret"),
        ("OBJECT_STORAGE_TENANT", TENANT),
        ("OBJECT_STORAGE_CLIENT_ID", CLIENT_ID),
        ("OBJECT_STORAGE_SECRET_ACCESS_KEY", SECRET),
        ("OBJECT_STORAGE_ENDPOINT", "http://127.0.0.1:1"),
    ]))
    .err()
    .expect("http endpoint");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_AUTH needs an https OBJECT_STORAGE_ENDPOINT: Entra tokens travel over TLS only"
    );
    // Unknown protocol and unknown auth kind.
    let err = create_object_storage(&env(&[("OBJECT_STORAGE_PROTOCOL", "gcs")]))
        .err()
        .expect("protocol");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_PROTOCOL must be \"s3\" or \"azure-blob\""
    );
    let err = entra_auth_from_env(&env(&[("OBJECT_STORAGE_AUTH", "ssh-key")]))
        .err()
        .expect("auth kind");
    assert!(
        err.to_string().starts_with("OBJECT_STORAGE_AUTH must be"),
        "got {err}"
    );
    // Certificate bundle checks.
    let cert_env = |bundle: &str| {
        env(&[
            ("OBJECT_STORAGE_AUTH", "client-certificate"),
            ("OBJECT_STORAGE_TENANT", TENANT),
            ("OBJECT_STORAGE_CLIENT_ID", CLIENT_ID),
            ("OBJECT_STORAGE_CERTIFICATE", bundle),
        ])
    };
    // A bare word is read as a file path, not an inline bundle.
    let err = entra_auth_from_env(&cert_env("garbage"))
        .err()
        .expect("garbage");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_CERTIFICATE is neither a readable PEM file nor an inline PEM bundle; decode base64 bundles before setting them"
    );
    // A certificate without its key is not a bundle.
    let err = entra_auth_from_env(&cert_env(include_str!("azure_fixtures/certA.pem")))
        .err()
        .expect("cert only");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_CERTIFICATE must hold a PEM bundle with a certificate and its private key"
    );
    let junk = "-----BEGIN CERTIFICATE-----\naGVsbG8=\n-----END CERTIFICATE-----\n-----BEGIN PRIVATE KEY-----\naGVsbG8=\n-----END PRIVATE KEY-----";
    let err = entra_auth_from_env(&cert_env(junk))
        .err()
        .expect("junk der");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_CERTIFICATE is not usable: certificate does not parse"
    );
    let mismatched = format!(
        "{}{}",
        include_str!("azure_fixtures/certA.pem"),
        include_str!("azure_fixtures/keyB.pem")
    );
    let err = entra_auth_from_env(&cert_env(&mismatched))
        .err()
        .expect("mismatched pair");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_CERTIFICATE's certificate and private key do not pair"
    );
    // A bundle with literal \n escapes parses.
    let escaped = cert_bundle().replace('\n', "\\n");
    let ok = entra_auth_from_env(&cert_env(&escaped)).expect("escaped bundle");
    assert!(matches!(
        ok,
        Some(EntraAuthConfig::ClientCertificate { .. })
    ));
    // An unreadable federated token file fails at startup.
    let err = entra_auth_from_env(&env(&[
        ("OBJECT_STORAGE_AUTH", "federated-identity"),
        ("OBJECT_STORAGE_TENANT", TENANT),
        ("OBJECT_STORAGE_CLIENT_ID", CLIENT_ID),
        (
            "OBJECT_STORAGE_FEDERATED_TOKEN_FILE",
            "/nonexistent/fed-token",
        ),
    ]))
    .err()
    .expect("unreadable file");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_FEDERATED_TOKEN_FILE could not be read: /nonexistent/fed-token"
    );
    // The account-key default needs no Entra settings.
    assert!(entra_auth_from_env(&env(&[])).unwrap().is_none());
}

fn entra_client(port: u16, config: EntraAuthConfig) -> AzureBlobObjectStorage {
    let provider = Arc::new(EntraTokenProvider::with_bases(
        config,
        format!("http://127.0.0.1:{port}"),
        format!("http://127.0.0.1:{port}"),
    ));
    AzureBlobObjectStorage::with_idle_timeout(
        AzureConfig {
            container: CONTAINER.to_owned(),
            account: ACCOUNT.to_owned(),
            endpoint: Some(format!("http://127.0.0.1:{port}")),
            prefix: String::new(),
            auth: AzureAuth::Entra(provider),
        },
        Duration::from_secs(30),
    )
}

#[tokio::test]
async fn entra_kinds_get_and_renew_tokens() {
    let fed_path = std::env::temp_dir().join("rakazo-azure-fed-token.txt");
    std::fs::write(&fed_path, "file-assertion").unwrap();
    let fed_file = fed_path.to_string_lossy().into_owned();

    for (label, config) in [
        (
            "secret",
            EntraAuthConfig::ClientSecret {
                tenant: TENANT.to_owned(),
                client_id: CLIENT_ID.to_owned(),
                client_secret: SECRET.to_owned(),
            },
        ),
        (
            "certificate",
            EntraAuthConfig::ClientCertificate {
                tenant: TENANT.to_owned(),
                client_id: CLIENT_ID.to_owned(),
                certificate: Arc::new(certificate_bundle(&cert_bundle()).unwrap()),
            },
        ),
        (
            "federated",
            EntraAuthConfig::FederatedIdentity {
                tenant: TENANT.to_owned(),
                client_id: CLIENT_ID.to_owned(),
                token_file: fed_file.clone(),
            },
        ),
        (
            "managed",
            EntraAuthConfig::ManagedIdentity {
                client_id: Some(CLIENT_ID.to_owned()),
            },
        ),
    ] {
        let state = Arc::new(FakeState::default());
        // A 301-second lifetime puts renewal one second after the
        // fetch (five-minute skew), so the second call below still
        // hits the cache but a later one renews.
        *state.expires_in.lock().unwrap() = 301;
        let port = start_fake(Arc::clone(&state)).await;
        let client = entra_client(port, config);

        client
            .put("kind", bytes_stream(b"data".to_vec()))
            .await
            .unwrap_or_else(|e| panic!("{label} put: {e:?}"));
        let got = collect(client.get("kind").await.unwrap()).await.unwrap();
        assert_eq!(got, b"data", "{label}");
        assert_eq!(
            state.token_requests.load(Ordering::SeqCst),
            1,
            "{label} first fetch"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        client
            .put("kind2", bytes_stream(b"data".to_vec()))
            .await
            .unwrap();
        assert_eq!(
            state.token_requests.load(Ordering::SeqCst),
            2,
            "{label} renewal"
        );
        assert_eq!(state.sig_failures.load(Ordering::SeqCst), 0, "{label}");
        if label == "managed" {
            assert!(
                *state.metadata_header_seen.lock().unwrap(),
                "Metadata header"
            );
            let query = state.last_token_query.lock().unwrap().clone();
            assert!(query.contains("api-version=2019-08-01"), "query: {query}");
            assert!(
                query.contains(&format!("client_id={CLIENT_ID}")),
                "query: {query}"
            );
        }
        if label == "federated" {
            let form = state.last_token_form.lock().unwrap().clone();
            assert!(form.contains("file-assertion"), "form: {form}");
        }
    }
    let _ = std::fs::remove_file(&fed_path);
}

#[tokio::test]
async fn certificate_assertion_shape_and_single_fetch() {
    use x509_parser::prelude::FromDer;

    let state = Arc::new(FakeState::default());
    let port = start_fake(Arc::clone(&state)).await;
    let cert_pem = include_str!("azure_fixtures/certA.pem");
    let client = entra_client(
        port,
        EntraAuthConfig::ClientCertificate {
            tenant: TENANT.to_owned(),
            client_id: CLIENT_ID.to_owned(),
            certificate: Arc::new(certificate_bundle(&cert_bundle()).unwrap()),
        },
    );
    // Two concurrent uploads share one token fetch.
    let (first, second) = futures_util::join!(
        client.put("a", bytes_stream(b"1".to_vec())),
        client.put("b", bytes_stream(b"2".to_vec())),
    );
    first.unwrap();
    second.unwrap();
    assert_eq!(state.token_requests.load(Ordering::SeqCst), 1);

    // The recorded assertion: x5t thumbprint and a signature the
    // certificate public key verifies.
    let raw_form = state.last_token_form.lock().unwrap().clone();
    let form: HashMap<String, String> = raw_form
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_owned(), percent_decode(v)))
        .collect();
    let assertion = form["client_assertion"].clone();
    let mut parts = assertion.split('.');
    let header = parts.next().unwrap();
    let payload = parts.next().unwrap();
    let signature = parts.next().unwrap();
    let header_json: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).unwrap()).unwrap();
    assert_eq!(
        header_json["x5t"].as_str(),
        Some(thumbprint_of(cert_pem).as_str())
    );
    assert_eq!(header_json["alg"].as_str(), Some("RS256"));
    assert_eq!(
        form["client_assertion_type"],
        "urn:ietf:params:oauth:client-assertion-type:jwt-bearer"
    );
    let der = pem_der(cert_pem);
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(&der).unwrap();
    let spki = cert.public_key().raw;
    let signed = format!("{header}.{payload}");
    let sig = URL_SAFE_NO_PAD.decode(signature).unwrap();
    aws_lc_rs::signature::UnparsedPublicKey::new(
        &aws_lc_rs::signature::RSA_PKCS1_2048_8192_SHA256,
        spki,
    )
    .verify(signed.as_bytes(), &sig)
    .expect("assertion signature verifies against the certificate key");
    assert!(form["client_id"].contains(CLIENT_ID));
}

fn pem_der(pem: &str) -> Vec<u8> {
    let b64: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    B64.decode(b64).unwrap()
}

fn thumbprint_of(pem: &str) -> String {
    let digest = Sha1::digest(pem_der(pem));
    URL_SAFE_NO_PAD.encode(digest.as_slice())
}
