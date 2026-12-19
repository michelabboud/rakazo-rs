//! S3-compatible object storage (T47-3 to T47-8): SigV4-signed
//! single and multipart PUTs (16 MiB parts, three in flight),
//! streamed GETs with a 60 s idle bound, paged listing, batched
//! deletes, and passing-outage retries. TS:
//! `s3-object-storage.ts`. Addresses and keys are never logged.

use std::{collections::VecDeque, time::Duration};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;

use super::parts::{PartReader, upload_parts};
use super::sigv4::{
    EMPTY_PAYLOAD_HASH, Signer, amz_date, canonical_query, canonical_uri, sha256_hex,
};
use super::{ByteStream, ObjectStorage, S3Config, StorageError, StoredObject};

const DELETE_BATCH: usize = 1000;
/// Silence tolerated from the store while a request waits on it:
/// inactivity, not duration, so a large transfer keeps reseting
/// the clock while traffic flows (T47-4).
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Passing failures are tried again up to three times (T47-7).
const MAX_RETRIES: u32 = 3;
const RETRY_BASE: Duration = Duration::from_millis(100);

const PASSING_STATUSES: [u16; 6] = [408, 429, 500, 502, 503, 504];
const PASSING_NAMES: [&str; 4] = [
    "SlowDown",
    "ServiceUnavailable",
    "InternalError",
    "RequestTimeout",
];

fn is_passing_status(status: u16) -> bool {
    PASSING_STATUSES.contains(&status)
}

fn is_passing_name(code: &str) -> bool {
    PASSING_NAMES.contains(&code)
}

fn is_passing_transport(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect()
}

fn backoff(retry: u32) -> Duration {
    RETRY_BASE * (1 << retry)
}

fn unavailable() -> StorageError {
    tracing::warn!("object storage unavailable");
    StorageError::Unavailable
}

#[derive(Clone)]
pub struct S3ObjectStorage {
    config: S3Config,
    client: reqwest::Client,
    idle: Duration,
}

struct Endpoint {
    scheme: String,
    host: String,
    base_path: String,
}

impl S3ObjectStorage {
    pub fn new(config: S3Config) -> Self {
        Self::with_idle_timeout(config, IDLE_TIMEOUT)
    }

    pub fn with_idle_timeout(config: S3Config, idle: Duration) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(idle)
            .read_timeout(idle)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            client,
            idle,
        }
    }

    fn signer(&self) -> Signer {
        Signer::new(
            &self.config.access_key_id,
            &self.config.secret_access_key,
            &self.config.region,
            "s3",
        )
    }

    fn endpoint(&self) -> Endpoint {
        match &self.config.endpoint {
            None => {
                let region_host = format!("s3.{}.amazonaws.com", self.config.region);
                let host = if self.config.path_style {
                    region_host
                } else {
                    format!("{}.{region_host}", self.config.bucket)
                };
                Endpoint {
                    scheme: "https".to_owned(),
                    host,
                    base_path: String::new(),
                }
            }
            Some(endpoint) => {
                let (scheme, rest) = endpoint
                    .split_once("://")
                    .expect("endpoint validated at config time");
                let (authority, base_path) = match rest.split_once('/') {
                    Some((authority, path)) => (authority, format!("/{path}")),
                    None => (rest, String::new()),
                };
                let host = if self.config.path_style {
                    authority.to_owned()
                } else {
                    format!("{}.{authority}", self.config.bucket)
                };
                Endpoint {
                    scheme: scheme.to_owned(),
                    host,
                    base_path: base_path.trim_end_matches('/').to_owned(),
                }
            }
        }
    }

    /// (url, host, raw path) for one object key, prefix applied.
    fn object_parts(&self, key: &str) -> (String, String, String) {
        let endpoint = self.endpoint();
        let full_key = format!("{}{key}", self.config.prefix);
        let raw_path = if self.config.path_style {
            format!("{}/{}/{full_key}", endpoint.base_path, self.config.bucket)
        } else {
            format!(
                "{endpoint_base}/{full_key}",
                endpoint_base = endpoint.base_path
            )
        };
        let raw_path = if raw_path.starts_with('/') {
            raw_path
        } else {
            format!("/{raw_path}")
        };
        (
            format!(
                "{}://{}{}",
                endpoint.scheme,
                endpoint.host,
                canonical_uri(&raw_path)
            ),
            endpoint.host,
            raw_path,
        )
    }

    fn bucket_parts(&self) -> (String, String, String) {
        let endpoint = self.endpoint();
        let raw_path = if self.config.path_style {
            format!("{}/{}", endpoint.base_path, self.config.bucket)
        } else if endpoint.base_path.is_empty() {
            "/".to_owned()
        } else {
            endpoint.base_path.clone()
        };
        let raw_path = if raw_path.starts_with('/') || raw_path.is_empty() {
            raw_path
        } else {
            format!("/{raw_path}")
        };
        (
            format!(
                "{}://{}{}",
                endpoint.scheme,
                endpoint.host,
                canonical_uri(&raw_path)
            ),
            endpoint.host,
            raw_path,
        )
    }

    fn authorized(
        &self,
        method: &str,
        host: &str,
        raw_path: &str,
        query: &[(String, String)],
        payload_hash: &str,
    ) -> (String, String, String) {
        let date = amz_date(Utc::now());
        let authorization =
            self.signer()
                .authorization(method, host, raw_path, query, payload_hash, &date, &[]);
        (authorization, date, payload_hash.to_owned())
    }

    fn request(
        &self,
        method: reqwest::Method,
        url: String,
        authorization: String,
        date: String,
        payload_hash: String,
        body: Option<Bytes>,
    ) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .request(method, url)
            .header("Authorization", authorization)
            .header("x-amz-date", date)
            .header("x-amz-content-sha256", payload_hash);
        if let Some(body) = body {
            req = req.body(body);
        }
        req
    }

    /// One signed request with passing-outage retries. Statuses
    /// under 400 and 404 pass through for the caller to read; other
    /// error statuses become `Unavailable` (passing) or `Refused`.
    async fn execute<F>(&self, mut make: F) -> Result<reqwest::Response, StorageError>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        let mut retry = 0u32;
        loop {
            match make().send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    if status < 400 || status == 404 {
                        return Ok(resp);
                    }
                    let mut resp = resp;
                    let text = read_bounded_text(&mut resp).await;
                    let code = xml_value(&text, "Code");
                    let passing =
                        is_passing_status(status) || code.as_deref().is_some_and(is_passing_name);
                    if !passing {
                        return Err(StorageError::Refused(refusal_text(status, code.as_deref())));
                    }
                    if retry >= MAX_RETRIES {
                        return Err(unavailable());
                    }
                }
                Err(err) => {
                    if !is_passing_transport(&err) {
                        return Err(StorageError::Refused(
                            "Object storage request failed".to_owned(),
                        ));
                    }
                    if retry >= MAX_RETRIES {
                        return Err(unavailable());
                    }
                }
            }
            retry += 1;
            tokio::time::sleep(backoff(retry - 1)).await;
        }
    }

    async fn put_single(&self, key: &str, bytes: Vec<u8>) -> Result<(), StorageError> {
        let (url, host, raw_path) = self.object_parts(key);
        let payload_hash = sha256_hex(&bytes);
        let body = Bytes::from(bytes);
        let this = self.clone();
        let resp = self
            .execute(|| {
                let (authorization, date, hash) =
                    this.authorized("PUT", &host, &raw_path, &[], &payload_hash);
                this.request(
                    reqwest::Method::PUT,
                    url.clone(),
                    authorization,
                    date,
                    hash,
                    Some(body.clone()),
                )
            })
            .await?;
        expect_status(resp.status().as_u16(), 200)
    }

    async fn create_multipart(&self, key: &str) -> Result<String, StorageError> {
        let (url, host, raw_path) = self.object_parts(key);
        let query = vec![("uploads".to_owned(), String::new())];
        let full_url = with_query(url, &query);
        let this = self.clone();
        let mut resp = self
            .execute(|| {
                let (authorization, date, hash) =
                    this.authorized("POST", &host, &raw_path, &query, EMPTY_PAYLOAD_HASH);
                this.request(
                    reqwest::Method::POST,
                    full_url.clone(),
                    authorization,
                    date,
                    hash,
                    None,
                )
            })
            .await?;
        expect_status(resp.status().as_u16(), 200)?;
        let text = read_bounded_text(&mut resp).await;
        xml_value(&text, "UploadId")
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                StorageError::Source("Object storage did not start a multipart upload".to_owned())
            })
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        bytes: Vec<u8>,
        part_number: usize,
    ) -> Result<String, StorageError> {
        let (url, host, raw_path) = self.object_parts(key);
        let query = vec![
            ("partNumber".to_owned(), part_number.to_string()),
            ("uploadId".to_owned(), upload_id.to_owned()),
        ];
        let full_url = with_query(url, &query);
        let payload_hash = sha256_hex(&bytes);
        let body = Bytes::from(bytes);
        let this = self.clone();
        let resp = self
            .execute(|| {
                let (authorization, date, hash) =
                    this.authorized("PUT", &host, &raw_path, &query, &payload_hash);
                this.request(
                    reqwest::Method::PUT,
                    full_url.clone(),
                    authorization,
                    date,
                    hash,
                    Some(body.clone()),
                )
            })
            .await?;
        expect_status(resp.status().as_u16(), 200)?;
        resp.headers()
            .get("etag")
            .and_then(|value| value.to_str().ok())
            .filter(|etag| !etag.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                StorageError::Source("Object storage did not acknowledge an upload part".to_owned())
            })
    }

    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(usize, String)],
    ) -> Result<(), StorageError> {
        let (url, host, raw_path) = self.object_parts(key);
        let query = vec![("uploadId".to_owned(), upload_id.to_owned())];
        let full_url = with_query(url, &query);
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (number, etag) in parts {
            xml.push_str(&format!(
                "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>",
                xml_escape(etag)
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");
        let payload_hash = sha256_hex(xml.as_bytes());
        let body = Bytes::from(xml);
        let this = self.clone();
        let mut retry = 0u32;
        loop {
            let mut resp = self
                .execute(|| {
                    let (authorization, date, hash) =
                        this.authorized("POST", &host, &raw_path, &query, &payload_hash);
                    this.request(
                        reqwest::Method::POST,
                        full_url.clone(),
                        authorization,
                        date,
                        hash,
                        Some(body.clone()),
                    )
                    .header("Content-Type", "application/xml")
                })
                .await?;
            expect_status(resp.status().as_u16(), 200)?;
            let text = read_bounded_text(&mut resp).await;
            // A 200 can still carry an Error document; the SDK
            // surfaces it as the command failure.
            let Some(code) = xml_value(&text, "Code").filter(|_| {
                xml_value(&text, "Error").is_some()
                    || !text.contains("<CompleteMultipartUploadResult")
            }) else {
                return Ok(());
            };
            if !is_passing_name(&code) {
                return Err(StorageError::Refused(refusal_text(200, Some(&code))));
            }
            if retry >= MAX_RETRIES {
                return Err(unavailable());
            }
            retry += 1;
            tokio::time::sleep(backoff(retry - 1)).await;
        }
    }

    async fn abort_multipart(&self, key: &str, upload_id: &str) {
        let (url, host, raw_path) = self.object_parts(key);
        let query = vec![("uploadId".to_owned(), upload_id.to_owned())];
        let full_url = with_query(url, &query);
        let this = self.clone();
        let _ = this
            .execute(|| {
                let (authorization, date, hash) =
                    this.authorized("DELETE", &host, &raw_path, &query, EMPTY_PAYLOAD_HASH);
                this.request(
                    reqwest::Method::DELETE,
                    full_url.clone(),
                    authorization,
                    date,
                    hash,
                    None,
                )
            })
            .await;
    }
}

impl ObjectStorage for S3ObjectStorage {
    fn put(&self, key: &str, body: ByteStream) -> super::BoxFuture<'_, Result<(), StorageError>> {
        let this = self.clone();
        let key = key.to_owned();
        Box::pin(async move {
            let mut reader = PartReader::new(body);
            let first = reader.next_part().await?;
            let second = match &first {
                Some(_) => reader.next_part().await?,
                None => None,
            };
            let Some(first) = first else {
                // An empty stream is one zero-byte PUT, as in TS.
                return this.put_single(&key, Vec::new()).await;
            };
            let Some(second) = second else {
                return this.put_single(&key, first).await;
            };
            let upload_id = this.create_multipart(&key).await?;
            let upload_key = key.clone();
            let upload_id_for_parts = upload_id.clone();
            let me = this.clone();
            let upload = std::sync::Arc::new(move |bytes: Vec<u8>, number: usize| {
                let me = me.clone();
                let key = upload_key.clone();
                let upload_id = upload_id_for_parts.clone();
                async move { me.upload_part(&key, &upload_id, bytes, number).await }
            });
            let outcome = upload_parts(vec![first, second], &mut reader, upload).await;
            match outcome {
                Ok(parts) => {
                    let numbered: Vec<(usize, String)> = parts
                        .into_iter()
                        .enumerate()
                        .map(|(index, etag)| (index + 1, etag))
                        .collect();
                    match this.complete_multipart(&key, &upload_id, &numbered).await {
                        Ok(()) => Ok(()),
                        Err(err) => {
                            this.abort_multipart(&key, &upload_id).await;
                            Err(err)
                        }
                    }
                }
                Err(err) => {
                    this.abort_multipart(&key, &upload_id).await;
                    Err(err)
                }
            }
        })
    }

    fn get(&self, key: &str) -> super::BoxFuture<'_, Result<ByteStream, StorageError>> {
        let this = self.clone();
        let key = key.to_owned();
        Box::pin(async move {
            let (url, host, raw_path) = this.object_parts(&key);
            let resp = this
                .execute(|| {
                    let (authorization, date, hash) =
                        this.authorized("GET", &host, &raw_path, &[], EMPTY_PAYLOAD_HASH);
                    this.request(
                        reqwest::Method::GET,
                        url.clone(),
                        authorization,
                        date,
                        hash,
                        None,
                    )
                })
                .await?;
            if resp.status().as_u16() == 404 {
                return Err(StorageError::NotFound);
            }
            expect_status(resp.status().as_u16(), 200)?;
            let idle = this.idle;
            let stream = futures_util::stream::unfold(resp, move |mut resp| async move {
                match tokio::time::timeout(idle, resp.chunk()).await {
                    Ok(Ok(Some(bytes))) => Some((Ok(bytes), resp)),
                    Ok(Ok(None)) => None,
                    Ok(Err(err)) => {
                        let mapped = if is_passing_transport(&err) || err.is_timeout() {
                            unavailable()
                        } else {
                            StorageError::Source("Object storage body read failed".to_owned())
                        };
                        Some((Err(mapped), resp))
                    }
                    Err(_elapsed) => Some((Err(unavailable()), resp)),
                }
            });
            Ok(stream.boxed())
        })
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
    ) -> super::BoxStream<'a, Result<StoredObject, StorageError>> {
        let this = self.clone();
        let prefix = prefix.to_owned();
        let stream = futures_util::stream::unfold(
            ListState {
                this,
                prefix,
                token: None,
                buffer: VecDeque::new(),
                done: false,
            },
            |mut state| async move {
                loop {
                    if state.done {
                        return None;
                    }
                    if let Some(object) = state.buffer.pop_front() {
                        if state.buffer.is_empty() && state.token.is_none() {
                            state.done = true;
                        }
                        return Some((Ok(object), state));
                    }
                    match state
                        .this
                        .list_page(&state.prefix, state.token.as_deref())
                        .await
                    {
                        Ok((objects, next)) => {
                            state.token = next;
                            state.buffer.extend(objects);
                            if state.buffer.is_empty() && state.token.is_none() {
                                return None;
                            }
                        }
                        Err(err) => {
                            state.done = true;
                            return Some((Err(err), state));
                        }
                    }
                }
            },
        );
        Box::pin(stream)
    }

    fn delete(&self, keys: &[String]) -> super::BoxFuture<'_, Result<(), StorageError>> {
        let this = self.clone();
        let keys = keys.to_vec();
        Box::pin(async move {
            for batch in keys.chunks(DELETE_BATCH) {
                this.delete_batch(batch).await?;
            }
            Ok(())
        })
    }
}

struct ListState {
    this: S3ObjectStorage,
    prefix: String,
    token: Option<String>,
    buffer: VecDeque<StoredObject>,
    done: bool,
}

impl S3ObjectStorage {
    async fn list_page(
        &self,
        prefix: &str,
        token: Option<&str>,
    ) -> Result<(Vec<StoredObject>, Option<String>), StorageError> {
        let (url, host, raw_path) = self.bucket_parts();
        let mut query = vec![
            ("list-type".to_owned(), "2".to_owned()),
            (
                "prefix".to_owned(),
                format!("{}{prefix}", self.config.prefix),
            ),
        ];
        if let Some(token) = token {
            query.push(("continuation-token".to_owned(), token.to_owned()));
        }
        let full_url = with_query(url, &query);
        let this = self.clone();
        let mut resp = self
            .execute(|| {
                let (authorization, date, hash) =
                    this.authorized("GET", &host, &raw_path, &query, EMPTY_PAYLOAD_HASH);
                this.request(
                    reqwest::Method::GET,
                    full_url.clone(),
                    authorization,
                    date,
                    hash,
                    None,
                )
            })
            .await?;
        expect_status(resp.status().as_u16(), 200)?;
        let text = read_bounded_text(&mut resp).await;
        let mut objects = Vec::new();
        for block in xml_blocks(&text, "Contents") {
            let Some(full_key) = xml_value(&block, "Key") else {
                continue;
            };
            if !full_key.starts_with(&self.config.prefix) {
                continue;
            }
            let last_modified = xml_value(&block, "LastModified")
                .and_then(|value| DateTime::parse_from_rfc3339(&value).ok())
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_default();
            objects.push(StoredObject {
                key: full_key[self.config.prefix.len()..].to_owned(),
                last_modified,
            });
        }
        let truncated = xml_value(&text, "IsTruncated").as_deref() == Some("true");
        let next = if truncated {
            xml_value(&text, "NextContinuationToken").filter(|t| !t.is_empty())
        } else {
            None
        };
        // A truncated page that hands back no token cannot advance.
        Ok((objects, next))
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        let (url, host, raw_path) = self.bucket_parts();
        let query = vec![("delete".to_owned(), String::new())];
        let full_url = with_query(url, &query);
        let mut xml = String::from(
            "<Delete xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Quiet>true</Quiet>",
        );
        for key in keys {
            xml.push_str(&format!(
                "<Object><Key>{}</Key></Object>",
                xml_escape(&format!("{}{key}", self.config.prefix))
            ));
        }
        xml.push_str("</Delete>");
        let payload_hash = sha256_hex(xml.as_bytes());
        let body = Bytes::from(xml);
        let this = self.clone();
        let mut resp = self
            .execute(|| {
                let (authorization, date, hash) =
                    this.authorized("POST", &host, &raw_path, &query, &payload_hash);
                this.request(
                    reqwest::Method::POST,
                    full_url.clone(),
                    authorization,
                    date,
                    hash,
                    Some(body.clone()),
                )
                .header("Content-Type", "application/xml")
            })
            .await?;
        expect_status(resp.status().as_u16(), 200)?;
        let text = read_bounded_text(&mut resp).await;
        let errors = xml_blocks(&text, "Error");
        if errors.is_empty() {
            return Ok(());
        }
        let codes: Vec<String> = errors
            .iter()
            .map(|block| xml_value(block, "Code").unwrap_or_default())
            .collect();
        let failure = format!("Object storage could not delete {} objects", errors.len());
        if codes
            .iter()
            .all(|code| !code.is_empty() && is_passing_name(code))
        {
            Err(unavailable())
        } else {
            Err(StorageError::Refused(failure))
        }
    }
}

fn with_query(url: String, query: &[(String, String)]) -> String {
    if query.is_empty() {
        url
    } else {
        format!("{url}?{}", canonical_query(query))
    }
}

fn expect_status(status: u16, expected: u16) -> Result<(), StorageError> {
    if status == expected {
        Ok(())
    } else {
        Err(StorageError::Refused(refusal_text(status, None)))
    }
}

fn refusal_text(status: u16, code: Option<&str>) -> String {
    match code {
        Some(code) if !code.is_empty() => {
            format!("Object storage request failed with status {status}: {code}")
        }
        _ => format!("Object storage request failed with status {status}"),
    }
}

/// Read a small XML body whole (error pages and listings are
/// bounded by the store; lists page at the server's own size).
async fn read_bounded_text(resp: &mut reqwest::Response) -> String {
    let mut text = String::new();
    while let Ok(Some(bytes)) = resp.chunk().await {
        text.push_str(&String::from_utf8_lossy(&bytes));
        if text.len() > 16 * 1024 * 1024 {
            break;
        }
    }
    text
}

pub fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn xml_unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        let Some(end) = tail.find(';') else {
            out.push('&');
            rest = tail;
            continue;
        };
        let entity = &tail[..end];
        match entity {
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "amp" => out.push('&'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let decoded = entity
                    .strip_prefix("#x")
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| {
                        entity
                            .strip_prefix('#')
                            .and_then(|dec| dec.parse::<u32>().ok())
                    })
                    .and_then(char::from_u32);
                match decoded {
                    Some(ch) => out.push(ch),
                    None => {
                        out.push('&');
                        out.push_str(entity);
                        out.push(';');
                    }
                }
            }
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Every `<tag>…</tag>` block's inner XML, in document order.
pub(crate) fn xml_blocks(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let Some(gt) = rest[start..].find('>') else {
            break;
        };
        let content_start = start + gt + 1;
        let Some(end) = rest[content_start..].find(&close) else {
            break;
        };
        out.push(rest[content_start..content_start + end].to_owned());
        rest = &rest[content_start + end + close.len()..];
    }
    out
}

pub(crate) fn xml_value(xml: &str, tag: &str) -> Option<String> {
    xml_blocks(xml, tag)
        .into_iter()
        .next()
        .map(|inner| xml_unescape(inner.trim()))
}
