//! TOOL-47 acceptance against a loopback fake S3 that recomputes
//! every SigV4 signature from the request it received, serves
//! objects/multipart/list/delete semantics in memory, and can
//! inject outages, refusals, dropped and silent connections.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use rakazo_adapters::object_storage::{
    ByteStream, ObjectStorage, S3Config, StorageError, create_object_storage, env_from_process,
    s3::S3ObjectStorage,
    sigv4::{Signer, sha256_hex},
};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

type HmacSha256 = Hmac<Sha256>;

#[derive(Default)]
struct FakeState {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    uploads: Mutex<HashMap<String, HashMap<u32, Vec<u8>>>>,
    requests: AtomicU64,
    part_requests: AtomicU64,
    bytes_counted: AtomicU64,
    delete_requests: AtomicU64,
    fail_next: Mutex<u32>,
    fail_status: Mutex<u16>,
    fail_code: Mutex<String>,
    always_fail: AtomicBool,
    refuse_always: Mutex<Option<(u16, String)>>,
    silence: AtomicBool,
    discard_big: AtomicBool,
    delete_errors: Mutex<HashMap<String, String>>,
    page_size: Mutex<usize>,
    sig_failures: AtomicU64,
}

struct Fake {
    port: u16,
}

const ACCESS: &str = "AKIAIOSFODNN7EXAMPLE";
const SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
const BUCKET: &str = "test-bucket";

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn test_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Independent recomputation of the expected signature from the
/// received request line and headers.
fn verify_signature(
    method: &str,
    raw_path: &str,
    raw_query: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> bool {
    let get = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    let Some(authorization) = get("authorization") else {
        return false;
    };
    let field = |marker: &str| -> Option<String> {
        let at = authorization.find(marker)? + marker.len();
        let rest = &authorization[at..];
        Some(rest.split(',').next().unwrap_or(rest).trim().to_owned())
    };
    let (signed_headers, signature, credential) = (
        field("SignedHeaders="),
        field("Signature="),
        field("Credential="),
    );
    let (Some(signed_headers), Some(signature), Some(credential)) =
        (signed_headers, signature, credential)
    else {
        return false;
    };
    let scope_parts: Vec<&str> = credential.split('/').collect();
    if scope_parts.len() != 5 || scope_parts[0] != ACCESS {
        return false;
    }
    let (date_stamp, region, service) = (scope_parts[1], scope_parts[2], scope_parts[3]);
    let amz_date = get("x-amz-date").unwrap_or("");
    // Canonical URI: decode the received path, re-encode segments.
    let decoded_path = percent_decode(raw_path);
    let canonical_uri = if decoded_path.is_empty() {
        "/".to_owned()
    } else {
        decoded_path
            .split('/')
            .map(test_encode)
            .collect::<Vec<_>>()
            .join("/")
    };
    // Canonical query from the raw pairs.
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
    let canonical_query = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", test_encode(k), test_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let mut names: Vec<&str> = signed_headers.split(';').collect();
    names.sort_unstable();
    let canonical_headers = names
        .iter()
        .map(|name| format!("{name}:{}\n", get(name).unwrap_or("").trim()))
        .collect::<String>();
    let payload_hash = get("x-amz-content-sha256").unwrap_or("");
    // The payload hash must be the real hash of what arrived.
    if sha256_hex(body) != payload_hash {
        return false;
    }
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{}\n{payload_hash}",
        signed_headers
    );
    let scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac(format!("AWS4{SECRET}").as_bytes(), date_stamp.as_bytes());
    let k_region = hmac(&k_date, region.as_bytes());
    let k_service = hmac(&k_region, service.as_bytes());
    let k_signing = hmac(&k_service, b"aws4_request");
    let expected: String = hmac(&k_signing, string_to_sign.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if expected != signature {
        eprintln!(
            "SIG MISMATCH method={method} path={raw_path} query={raw_query}\ncanonical:\n{canonical_request}\nprovided: {signature}\nexpected: {expected}\nheaders: {headers:?}"
        );
    }
    expected == signature
}

fn xml_error(status: u16, code: &str, message: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    (
        status,
        vec![("Content-Type".into(), "application/xml".into())],
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{message}</Message></Error>"
        )
        .into_bytes(),
    )
}

async fn handle(
    state: Arc<FakeState>,
    method: String,
    raw_path: String,
    raw_query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    state.requests.fetch_add(1, Ordering::SeqCst);
    if !verify_signature(&method, &raw_path, &raw_query, &headers, &body) {
        state.sig_failures.fetch_add(1, Ordering::SeqCst);
        return xml_error(403, "SignatureDoesNotMatch", "signature mismatch");
    }
    if state.always_fail.load(Ordering::SeqCst) {
        let (status, code) = (
            *state.fail_status.lock().unwrap(),
            state.fail_code.lock().unwrap().clone(),
        );
        return xml_error(status, &code, "injected outage");
    }
    {
        let mut remaining = state.fail_next.lock().unwrap();
        if *remaining > 0 {
            *remaining -= 1;
            let (status, code) = (
                *state.fail_status.lock().unwrap(),
                state.fail_code.lock().unwrap().clone(),
            );
            return xml_error(status, &code, "injected transient failure");
        }
    }
    if let Some((status, code)) = state.refuse_always.lock().unwrap().clone() {
        return xml_error(status, &code, "injected refusal");
    }

    let decoded = percent_decode(&raw_path);
    let query: HashMap<String, String> = raw_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        })
        .collect();
    // Path-style: /{bucket}/{key...}
    let key_of = |decoded: &str| -> String {
        let stem = format!("/{BUCKET}/");
        decoded.strip_prefix(&stem).unwrap_or("").to_owned()
    };
    let object_key = key_of(&decoded);
    let big_discard = state.discard_big.load(Ordering::SeqCst) && object_key.starts_with("big/");

    match method.as_str() {
        "PUT" if query.contains_key("partNumber") => {
            state.part_requests.fetch_add(1, Ordering::SeqCst);
            state
                .bytes_counted
                .fetch_add(body.len() as u64, Ordering::SeqCst);
            let upload_id = query.get("uploadId").cloned().unwrap_or_default();
            let part: u32 = query
                .get("partNumber")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if !big_discard {
                state
                    .uploads
                    .lock()
                    .unwrap()
                    .entry(upload_id)
                    .or_default()
                    .insert(part, body);
            }
            (
                200,
                vec![("ETag".into(), format!("\"etag-{part}\""))],
                Vec::new(),
            )
        }
        "PUT" => {
            state
                .bytes_counted
                .fetch_add(body.len() as u64, Ordering::SeqCst);
            if !big_discard {
                state.objects.lock().unwrap().insert(object_key, body);
            }
            (
                200,
                vec![("ETag".into(), "\"etag-single\"".into())],
                Vec::new(),
            )
        }
        "POST" if query.contains_key("uploads") => {
            let upload_id = format!("upload-{}", state.requests.load(Ordering::SeqCst));
            state
                .uploads
                .lock()
                .unwrap()
                .insert(upload_id.clone(), HashMap::new());
            (
                200,
                vec![("Content-Type".into(), "application/xml".into())],
                format!(
                    "<?xml version=\"1.0\"?><InitiateMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Bucket>{BUCKET}</Bucket><Key>{}</Key><UploadId>{}</UploadId></InitiateMultipartUploadResult>",
                    xml_escape(&object_key),
                    upload_id
                )
                .into_bytes(),
            )
        }
        "POST" if query.contains_key("uploadId") => {
            let upload_id = query.get("uploadId").cloned().unwrap_or_default();
            let mut parts: Vec<(u32, String)> = Vec::new();
            let mut rest = body.as_slice();
            while let Some(at) = find_subslice(rest, b"<PartNumber>") {
                let after = &rest[at + 12..];
                let end = find_subslice(after, b"</PartNumber>").unwrap_or(0);
                let number: u32 = std::str::from_utf8(&after[..end])
                    .unwrap_or("")
                    .trim()
                    .parse()
                    .unwrap_or(0);
                parts.push((number, String::new()));
                rest = &after[end..];
            }
            let uploads = state.uploads.lock().unwrap();
            let stored = uploads.get(&upload_id).cloned().unwrap_or_default();
            drop(uploads);
            let mut assembled = Vec::new();
            for (number, _) in &parts {
                if let Some(bytes) = stored.get(number) {
                    assembled.extend_from_slice(bytes);
                }
            }
            state
                .objects
                .lock()
                .unwrap()
                .insert(object_key.clone(), assembled);
            state.uploads.lock().unwrap().remove(&upload_id);
            (
                200,
                vec![("Content-Type".into(), "application/xml".into())],
                format!(
                    "<?xml version=\"1.0\"?><CompleteMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Bucket>{BUCKET}</Bucket><Key>{}</Key></CompleteMultipartUploadResult>",
                    xml_escape(&object_key)
                )
                .into_bytes(),
            )
        }
        "DELETE" if query.contains_key("uploadId") => {
            state
                .uploads
                .lock()
                .unwrap()
                .remove(query.get("uploadId").map(|s| s.as_str()).unwrap_or(""));
            (204, Vec::new(), Vec::new())
        }
        "GET" if query.contains_key("list-type") => list_response(&state, &query),
        "POST" if query.contains_key("delete") => delete_response(&state, &body),
        "GET" => match state.objects.lock().unwrap().get(&object_key).cloned() {
            Some(bytes) => (200, Vec::new(), bytes),
            None => {
                if big_discard {
                    (200, Vec::new(), Vec::new())
                } else {
                    xml_error(404, "NoSuchKey", "The specified key does not exist.")
                }
            }
        },
        _ => xml_error(400, "InvalidRequest", "unsupported fake operation"),
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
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

fn list_response(
    state: &FakeState,
    query: &HashMap<String, String>,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let prefix = query.get("prefix").cloned().unwrap_or_default();
    let offset: usize = query
        .get("continuation-token")
        .and_then(|token| token.parse().ok())
        .unwrap_or(0);
    let page_size = *state.page_size.lock().unwrap();
    let page_size = if page_size == 0 {
        usize::MAX
    } else {
        page_size
    };
    let mut keys: Vec<String> = state
        .objects
        .lock()
        .unwrap()
        .keys()
        .filter(|key| key.starts_with(&prefix))
        .cloned()
        .collect();
    keys.sort();
    let total = keys.len();
    let page: Vec<String> = keys.into_iter().skip(offset).take(page_size).collect();
    let next = offset + page.len();
    let truncated = next < total;
    let mut xml = format!(
        "<?xml version=\"1.0\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{BUCKET}</Name><Prefix>{}</Prefix><IsTruncated>{}</IsTruncated>",
        xml_escape(&prefix),
        truncated
    );
    for key in &page {
        xml.push_str(&format!(
            "<Contents><Key>{}</Key><LastModified>2026-01-01T00:00:00.000Z</LastModified><Size>1</Size></Contents>",
            xml_escape(key)
        ));
    }
    if truncated {
        xml.push_str(&format!(
            "<NextContinuationToken>{next}</NextContinuationToken>"
        ));
    }
    xml.push_str("</ListBucketResult>");
    (
        200,
        vec![("Content-Type".into(), "application/xml".into())],
        xml.into_bytes(),
    )
}

fn delete_response(state: &FakeState, body: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    state.delete_requests.fetch_add(1, Ordering::SeqCst);
    let xml = String::from_utf8_lossy(body);
    let keys = xml_values(&xml, "Key");
    let injected = state.delete_errors.lock().unwrap().clone();
    let mut result = String::from(
        "<?xml version=\"1.0\"?><DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
    );
    for key in &keys {
        if let Some(code) = injected.get(key) {
            result.push_str(&format!(
                "<Error><Key>{}</Key><Code>{}</Code><Message>denied</Message></Error>",
                xml_escape(key),
                xml_escape(code)
            ));
        } else {
            state.objects.lock().unwrap().remove(key);
            result.push_str(&format!(
                "<Deleted><Key>{}</Key></Deleted>",
                xml_escape(key)
            ));
        }
    }
    result.push_str("</DeleteResult>");
    (
        200,
        vec![("Content-Type".into(), "application/xml".into())],
        result.into_bytes(),
    )
}

async fn start_fake(state: Arc<FakeState>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let worker = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => continue,
            };
            let state = Arc::clone(&worker);
            tokio::spawn(async move {
                let _ = serve_connection(&mut socket, state).await;
            });
        }
    });
    Fake { port }
}

const BIG_TOTAL: u64 = 200 * 1024 * 1024;
const BIG_CHUNK: u64 = 1024 * 1024;

fn big_pattern(offset: u64) -> u8 {
    ((offset / BIG_CHUNK) % 251) as u8
}

async fn serve_connection(
    socket: &mut tokio::net::TcpStream,
    state: Arc<FakeState>,
) -> std::io::Result<()> {
    // Read headers.
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        if let Some(at) = find_subslice(&buf, b"\r\n\r\n") {
            break at + 4;
        }
        let n = socket.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 128 * 1024 {
            return Ok(());
        }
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
            let value = value.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name.trim().to_owned(), value));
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

    if state.silence.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_secs(3)).await;
    }

    let (raw_path, raw_query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (target.clone(), String::new()),
    };

    // A big discarded GET is streamed generated, never held whole.
    let decoded = percent_decode(&raw_path);
    let big_get = method == "GET"
        && state.discard_big.load(Ordering::SeqCst)
        && decoded.starts_with(&format!("/{BUCKET}/big/"));
    if big_get && verify_signature(&method, &raw_path, &raw_query, &headers, &[]) {
        state.requests.fetch_add(1, Ordering::SeqCst);
        let head =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {BIG_TOTAL}\r\nConnection: close\r\n\r\n");
        socket.write_all(head.as_bytes()).await?;
        let mut written: u64 = 0;
        while written < BIG_TOTAL {
            let n = BIG_CHUNK.min(BIG_TOTAL - written);
            let chunk = vec![big_pattern(written); n as usize];
            socket.write_all(&chunk).await?;
            written += n;
        }
        return Ok(());
    }

    let (status, resp_headers, resp_body) =
        handle(state, method, raw_path, raw_query, headers, body).await;
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        403 => "Forbidden",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp_body.len()
    );
    for (name, value) in &resp_headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("\r\n");
    socket.write_all(out.as_bytes()).await?;
    socket.write_all(&resp_body).await?;
    Ok(())
}

fn client_for(fake: &Fake, prefix: &str, idle: Duration) -> S3ObjectStorage {
    S3ObjectStorage::with_idle_timeout(
        S3Config {
            bucket: BUCKET.to_owned(),
            endpoint: Some(format!("http://127.0.0.1:{}", fake.port)),
            prefix: prefix.to_owned(),
            access_key_id: ACCESS.to_owned(),
            secret_access_key: SECRET.to_owned(),
            region: "us-east-1".to_owned(),
            path_style: true,
        },
        idle,
    )
}

fn bytes_stream(data: Vec<u8>) -> ByteStream {
    Box::pin(futures_util::stream::iter(vec![Ok(Bytes::from(data))]))
}

/// A stream of `total` bytes in 1 MiB pattern chunks, generated
/// on the fly (nothing big is held whole).
fn patterned_stream(total: u64) -> ByteStream {
    let stream = futures_util::stream::unfold(0u64, move |offset| async move {
        if offset >= total {
            return None;
        }
        let n = BIG_CHUNK.min(total - offset);
        Some((
            Ok(Bytes::from(vec![big_pattern(offset); n as usize])),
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

async fn count_stream(stream: ByteStream) -> Result<u64, StorageError> {
    let mut total = 0u64;
    let mut stream = stream;
    while let Some(item) = stream.next().await {
        total += item?.len() as u64;
    }
    Ok(total)
}

#[test]
fn sigv4_matches_aws_documentation_vector() {
    // The AWS SigV4 documentation example (IAM ListUsers): the
    // signature is the published value, with the payload-hash
    // header unsigned exactly as the example signs it.
    let signer = Signer::new(
        "AKIDEXAMPLE",
        "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        "us-east-1",
        "iam",
    );
    let payload = "Action=ListUsers&Version=2010-05-08";
    let authorization = signer.authorization_ex(
        "POST",
        "iam.amazonaws.com",
        "/",
        &[],
        &sha256_hex(payload.as_bytes()),
        "20150830T123600Z",
        &[(
            "content-type".to_owned(),
            "application/x-www-form-urlencoded; charset=utf-8".to_owned(),
        )],
        false,
    );
    assert!(
        authorization
            .contains("Signature=5d76d0de3e0ffe5a7a23cfce21b99d6f4e5060aad86bd9dc7c617f224e5b492a"),
        "got {authorization}"
    );
}

#[tokio::test]
async fn put_get_list_roundtrip() {
    let state = Arc::new(FakeState::default());
    let fake = start_fake(Arc::clone(&state)).await;
    let client = client_for(&fake, "pre/", Duration::from_secs(10));

    client
        .put(
            "dir/hello world.txt",
            bytes_stream(b"hello objects".to_vec()),
        )
        .await
        .unwrap();
    let got = collect(client.get("dir/hello world.txt").await.unwrap())
        .await
        .unwrap();
    assert_eq!(got, b"hello objects");

    client.put("empty", bytes_stream(Vec::new())).await.unwrap();
    let got = collect(client.get("empty").await.unwrap()).await.unwrap();
    assert!(got.is_empty());

    let missing = client.get("nope").await.err().expect("missing object");
    assert!(
        matches!(missing, StorageError::NotFound),
        "missing: {missing:?}"
    );

    let mut listed = Vec::new();
    let mut stream = client.list("");
    while let Some(item) = stream.next().await {
        listed.push(item.unwrap().key);
    }
    listed.sort();
    assert_eq!(listed, ["dir/hello world.txt", "empty"]);
    assert_eq!(
        state.sig_failures.load(Ordering::SeqCst),
        0,
        "every signature verified"
    );
}

#[tokio::test]
async fn multipart_part_boundaries() {
    let state = Arc::new(FakeState::default());
    let fake = start_fake(Arc::clone(&state)).await;
    let client = client_for(&fake, "", Duration::from_secs(30));
    let mib = 1024 * 1024u64;
    for (total, expect_parts) in [(16 * mib, 0u64), (16 * mib + 1, 2), (40 * mib, 3)] {
        let before = state.part_requests.load(Ordering::SeqCst);
        let key = format!("obj-{total}");
        client.put(&key, patterned_stream(total)).await.unwrap();
        let parts = state.part_requests.load(Ordering::SeqCst) - before;
        assert_eq!(parts, expect_parts, "total {total}");
        let got = collect(client.get(&key).await.unwrap()).await.unwrap();
        assert_eq!(got.len() as u64, total, "assembled size {total}");
        let expected_hash = {
            let mut hasher = Sha256::new();
            let mut offset = 0u64;
            while offset < total {
                let n = BIG_CHUNK.min(total - offset);
                hasher.update(vec![big_pattern(offset); n as usize]);
                offset += n;
            }
            hasher.finalize()
        };
        assert_eq!(Sha256::digest(&got).as_slice(), expected_hash.as_slice());
    }
    assert_eq!(state.sig_failures.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn outage_retries_then_unavailable_and_refusals() {
    let state = Arc::new(FakeState::default());
    *state.fail_status.lock().unwrap() = 503;
    *state.fail_code.lock().unwrap() = "SlowDown".to_owned();
    state.always_fail.store(true, Ordering::SeqCst);
    let fake = start_fake(Arc::clone(&state)).await;
    let client = client_for(&fake, "", Duration::from_secs(10));

    let started = Instant::now();
    let err = client
        .put("k", bytes_stream(b"x".to_vec()))
        .await
        .unwrap_err();
    assert!(matches!(err, StorageError::Unavailable), "outage: {err:?}");
    assert_eq!(
        state.requests.load(Ordering::SeqCst),
        4,
        "one try + three retries"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(600),
        "growing pauses"
    );

    // A refusal is not retried.
    state.always_fail.store(false, Ordering::SeqCst);
    *state.refuse_always.lock().unwrap() = Some((403, "AccessDenied".to_owned()));
    let before = state.requests.load(Ordering::SeqCst);
    let err = client
        .put("k", bytes_stream(b"x".to_vec()))
        .await
        .unwrap_err();
    assert!(matches!(err, StorageError::Refused(_)), "refusal: {err:?}");
    assert_eq!(state.requests.load(Ordering::SeqCst) - before, 1);

    // Two transient outages then success.
    *state.refuse_always.lock().unwrap() = None;
    *state.fail_next.lock().unwrap() = 2;
    let before = state.requests.load(Ordering::SeqCst);
    client.put("k", bytes_stream(b"ok".to_vec())).await.unwrap();
    assert_eq!(state.requests.load(Ordering::SeqCst) - before, 3);
}

#[tokio::test]
async fn silence_times_out_as_unavailable() {
    let state = Arc::new(FakeState::default());
    state.silence.store(true, Ordering::SeqCst);
    let fake = start_fake(Arc::clone(&state)).await;
    let client = client_for(&fake, "", Duration::from_millis(300));
    let started = Instant::now();
    let err = client
        .put("k", bytes_stream(b"x".to_vec()))
        .await
        .unwrap_err();
    assert!(matches!(err, StorageError::Unavailable), "silence: {err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "bounded: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn delete_batching_and_error_texts() {
    let state = Arc::new(FakeState::default());
    let fake = start_fake(Arc::clone(&state)).await;
    let client = client_for(&fake, "", Duration::from_secs(10));
    {
        let mut objects = state.objects.lock().unwrap();
        for i in 0..1001 {
            objects.insert(format!("bulk/{i}"), b"x".to_vec());
        }
    }
    let keys: Vec<String> = (0..1001).map(|i| format!("bulk/{i}")).collect();
    client.delete(&keys).await.unwrap();
    assert_eq!(
        state.delete_requests.load(Ordering::SeqCst),
        2,
        "1000 + 1 batches"
    );
    assert!(state.objects.lock().unwrap().is_empty());

    // Mixed per-object errors: the refusal names how many.
    {
        let mut objects = state.objects.lock().unwrap();
        objects.insert("d1".to_owned(), b"x".to_vec());
        objects.insert("d2".to_owned(), b"x".to_vec());
    }
    state
        .delete_errors
        .lock()
        .unwrap()
        .insert("d1".to_owned(), "SlowDown".to_owned());
    state
        .delete_errors
        .lock()
        .unwrap()
        .insert("d2".to_owned(), "AccessDenied".to_owned());
    let err = client
        .delete(&["d1".to_owned(), "d2".to_owned()])
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Object storage could not delete 2 objects",
        "got {err:?}"
    );

    // All passing errors: unavailable.
    state.delete_errors.lock().unwrap().remove("d2");
    let err = client.delete(&["d1".to_owned()]).await.unwrap_err();
    assert!(matches!(err, StorageError::Unavailable), "got {err:?}");
}

#[tokio::test]
async fn list_pagination_across_pages() {
    let state = Arc::new(FakeState::default());
    *state.page_size.lock().unwrap() = 2;
    let fake = start_fake(Arc::clone(&state)).await;
    let client = client_for(&fake, "pre/", Duration::from_secs(10));
    {
        let mut objects = state.objects.lock().unwrap();
        for key in ["pre/a", "pre/b", "pre/c", "pre/d", "pre/e", "outside"] {
            objects.insert(key.to_owned(), b"x".to_vec());
        }
    }
    let mut keys = Vec::new();
    let mut stream = client.list("");
    while let Some(item) = stream.next().await {
        keys.push(item.unwrap().key);
    }
    assert_eq!(keys, ["a", "b", "c", "d", "e"], "pages stripped, in order");

    let mut rest = Vec::new();
    let mut stream = client.list("c");
    while let Some(item) = stream.next().await {
        rest.push(item.unwrap().key);
    }
    // list("c") asks under the configured prefix: only pre/c matches.
    assert_eq!(rest, ["c"]);
    assert_eq!(state.sig_failures.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn source_failure_aborts_multipart() {
    let state = Arc::new(FakeState::default());
    let fake = start_fake(Arc::clone(&state)).await;
    let client = client_for(&fake, "", Duration::from_secs(30));
    let mib = 1024 * 1024u64;
    let failing: ByteStream = Box::pin(patterned_stream(20 * mib).chain(
        futures_util::stream::iter(vec![Err(StorageError::Source("boom".to_owned()))]),
    ));
    let err = client.put("doomed", failing).await.unwrap_err();
    assert!(matches!(err, StorageError::Source(_)), "got {err:?}");
    assert!(
        state.uploads.lock().unwrap().is_empty(),
        "multipart upload aborted after source failure"
    );
    assert!(!state.objects.lock().unwrap().contains_key("doomed"));
}

#[tokio::test]
async fn big_stream_counts_without_holding() {
    let state = Arc::new(FakeState::default());
    state.discard_big.store(true, Ordering::SeqCst);
    let fake = start_fake(Arc::clone(&state)).await;
    let client = client_for(&fake, "", Duration::from_secs(30));
    client
        .put("big/blob", patterned_stream(BIG_TOTAL))
        .await
        .unwrap();
    assert_eq!(
        state.bytes_counted.load(Ordering::SeqCst),
        BIG_TOTAL,
        "server counted every byte"
    );
    let got = count_stream(client.get("big/blob").await.unwrap())
        .await
        .unwrap();
    assert_eq!(got, BIG_TOTAL);
    assert_eq!(state.sig_failures.load(Ordering::SeqCst), 0);
}

#[test]
fn config_refusals_name_each_wrong_setting() {
    let base = |pairs: &[(&str, &str)]| {
        let mut env = env_from_process();
        env.retain(|key, _| !key.starts_with("OBJECT_STORAGE_"));
        for (key, value) in pairs {
            env.insert(key.to_string(), value.to_string());
        }
        env
    };
    let creds = [
        ("OBJECT_STORAGE_ACCESS_KEY_ID", "ak"),
        ("OBJECT_STORAGE_SECRET_ACCESS_KEY", "sk"),
    ];
    let with_bucket = |pairs: &[(&str, &str)]| {
        let mut env = base(creds.as_ref());
        env.insert("OBJECT_STORAGE_BUCKET".to_owned(), "b".to_owned());
        for (key, value) in pairs {
            env.insert(key.to_string(), value.to_string());
        }
        env
    };

    // Unknown protocol.
    let err = create_object_storage(&with_bucket(&[("OBJECT_STORAGE_PROTOCOL", "gcs")]))
        .err()
        .expect("protocol refused");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_PROTOCOL must be \"s3\" or \"azure-blob\""
    );
    // Entra under S3 with a bucket.
    let err = create_object_storage(&with_bucket(&[("OBJECT_STORAGE_AUTH", "managed-identity")]))
        .err()
        .expect("entra refused");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_AUTH applies only with OBJECT_STORAGE_PROTOCOL=azure-blob; unset it for S3"
    );
    // Same Entra setting is no refusal without a bucket.
    assert!(
        create_object_storage(&base(&[("OBJECT_STORAGE_AUTH", "managed-identity")]))
            .unwrap()
            .is_none()
    );
    // Bad endpoint (with bucket).
    let err = create_object_storage(&with_bucket(&[("OBJECT_STORAGE_ENDPOINT", "ftp://x")]))
        .err()
        .expect("endpoint refused");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_ENDPOINT must be an http(s) URL"
    );
    // Bucket without credentials.
    let err = create_object_storage(&base(&[("OBJECT_STORAGE_BUCKET", "b")]))
        .err()
        .expect("credentials refused");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_ACCESS_KEY_ID and OBJECT_STORAGE_SECRET_ACCESS_KEY are required with OBJECT_STORAGE_BUCKET"
    );
    // Bad path-style.
    let err = create_object_storage(&with_bucket(&[("OBJECT_STORAGE_PATH_STYLE", "yes")]))
        .err()
        .expect("path style refused");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_PATH_STYLE must be \"true\" or \"false\""
    );
    // Azure protocol is TOOL-48's branch: the S3-style secret is
    // refused as a non-base64 account key, and a base64 key (the
    // byte 7 repeated, as in the Azure suite) connects.
    let err = create_object_storage(&with_bucket(&[("OBJECT_STORAGE_PROTOCOL", "azure-blob")]))
        .err()
        .expect("azure key refused");
    assert_eq!(
        err.to_string(),
        "OBJECT_STORAGE_SECRET_ACCESS_KEY must be a base64 account key"
    );
    let azure_ok = with_bucket(&[
        ("OBJECT_STORAGE_PROTOCOL", "azure-blob"),
        (
            "OBJECT_STORAGE_SECRET_ACCESS_KEY",
            "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBw==",
        ),
    ]);
    assert!(create_object_storage(&azure_ok).unwrap().is_some());
    // Valid minimal S3 config connects.
    assert!(create_object_storage(&with_bucket(&[])).unwrap().is_some());
}
