//! Azure Blob storage behind the TOOL-47 trait (TOOL-48):
//! account-key or Entra authentication, one-request puts up to
//! 16 MiB and sequential blocks above it, paged listing, deletes
//! sixteen at a time with their snapshots. TS:
//! `azure-blob-object-storage.ts`.

use std::sync::Arc;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;

use super::config::target_from_env;
use super::entra::{EntraTokenProvider, entra_auth_from_env};
use super::parts::PartReader;
use super::s3::{xml_blocks, xml_escape, xml_value};
use super::shared_key::{SERVICE_VERSION, SharedKeyCredential};
use super::{ByteStream, ConfigError, EnvMap, ObjectStorage, StorageError, StoredObject};

/// Bounds each request attempt, from sending to response headers.
const TRY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const DELETE_CONCURRENCY: usize = 16;
const MAX_RETRIES: u32 = 3;
const RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(100);

fn is_passing_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

fn unavailable() -> StorageError {
    tracing::warn!("object storage unavailable");
    StorageError::Unavailable
}

fn refused_signin() -> StorageError {
    tracing::warn!("object storage sign-in refused");
    StorageError::Refused("Object storage sign-in was refused".to_owned())
}

fn setting<'a>(env: &'a EnvMap, key: &str) -> Option<&'a str> {
    env.get(key).map(|value| value.trim())
}

pub enum AzureAuth {
    AccountKey(SharedKeyCredential),
    Entra(Arc<EntraTokenProvider>),
}

/// Azure settings: the shared target (bucket = container, access
/// key id = account name under every kind) plus one credential.
pub struct AzureConfig {
    pub container: String,
    pub account: String,
    pub endpoint: Option<String>,
    pub prefix: String,
    pub auth: AzureAuth,
}

impl AzureConfig {
    pub fn from_env(env: &EnvMap) -> Result<Option<Self>, ConfigError> {
        let Some(target) = target_from_env(env)? else {
            return Ok(None);
        };
        let account =
            setting(env, "OBJECT_STORAGE_ACCESS_KEY_ID").filter(|value| !value.is_empty());
        let entra = entra_auth_from_env(env)?;
        if let Some(entra) = entra {
            let Some(account) = account else {
                return Err(ConfigError(
                    "OBJECT_STORAGE_ACCESS_KEY_ID (the storage account name) is required with OBJECT_STORAGE_BUCKET"
                        .to_owned(),
                ));
            };
            // Entra tokens travel over TLS only; say so at start.
            if target
                .endpoint
                .as_deref()
                .is_some_and(|endpoint| !endpoint.starts_with("https://"))
            {
                return Err(ConfigError(
                    "OBJECT_STORAGE_AUTH needs an https OBJECT_STORAGE_ENDPOINT: Entra tokens travel over TLS only"
                        .to_owned(),
                ));
            }
            return Ok(Some(Self {
                container: target.bucket,
                account: account.to_owned(),
                endpoint: target.endpoint,
                prefix: target.prefix,
                auth: AzureAuth::Entra(Arc::new(EntraTokenProvider::new(entra))),
            }));
        }
        let (Some(account), Some(secret)) = (
            account,
            setting(env, "OBJECT_STORAGE_SECRET_ACCESS_KEY").filter(|v| !v.is_empty()),
        ) else {
            return Err(ConfigError(
                "OBJECT_STORAGE_ACCESS_KEY_ID and OBJECT_STORAGE_SECRET_ACCESS_KEY are required with OBJECT_STORAGE_BUCKET"
                    .to_owned(),
            ));
        };
        let credential = SharedKeyCredential::new(account, secret)?;
        Ok(Some(Self {
            container: target.bucket,
            account: account.to_owned(),
            endpoint: target.endpoint,
            prefix: target.prefix,
            auth: AzureAuth::AccountKey(credential),
        }))
    }

    /// The service base URL (endpoint or the account default).
    fn base_url(&self) -> String {
        match &self.endpoint {
            Some(endpoint) => endpoint.trim_end_matches('/').to_owned(),
            None => format!("https://{}.blob.core.windows.net", self.account),
        }
    }
}

#[derive(Clone)]
pub struct AzureBlobObjectStorage {
    config: Arc<AzureConfig>,
    client: reqwest::Client,
    idle: std::time::Duration,
    try_timeout: std::time::Duration,
}

impl AzureBlobObjectStorage {
    pub fn new(config: AzureConfig) -> Self {
        Self::with_timeouts(config, IDLE_TIMEOUT, TRY_TIMEOUT)
    }

    pub fn with_idle_timeout(config: AzureConfig, idle: std::time::Duration) -> Self {
        Self::with_timeouts(config, idle, TRY_TIMEOUT)
    }

    pub fn with_timeouts(
        config: AzureConfig,
        idle: std::time::Duration,
        try_timeout: std::time::Duration,
    ) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(try_timeout)
            .read_timeout(idle)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config: Arc::new(config),
            client,
            idle,
            try_timeout,
        }
    }

    fn blob_url(&self, key: &str) -> (String, String) {
        // (wire URL, decoded path for the canonical resource)
        let full = format!("{}{key}", self.config.prefix);
        let mut path = format!("/{}", self.config.container);
        for segment in full.split('/') {
            path.push('/');
            path.push_str(&super::sigv4::uri_encode(segment, false));
        }
        let decoded = format!("/{}/{full}", self.config.container);
        (format!("{}{path}", self.config.base_url()), decoded)
    }

    fn container_url(&self) -> (String, String) {
        let decoded = format!("/{}", self.config.container);
        (format!("{}{}", self.config.base_url(), decoded), decoded)
    }

    /// Apply the configured credential to one request builder.
    /// `canonical_query` is the decoded (name, value) pairs the
    /// Shared Key string signs. Each call fetches a fresh Entra
    /// token (cached by the provider) so retries re-sign.
    #[allow(clippy::too_many_arguments)]
    async fn authorize(
        &self,
        mut req: reqwest::RequestBuilder,
        method: &str,
        decoded_path: &str,
        query: &[(String, String)],
        content_length: Option<usize>,
        content_type: Option<&str>,
        x_ms_date: &str,
        extra_xms: &[(String, String)],
    ) -> Result<reqwest::RequestBuilder, StorageError> {
        match &self.config.auth {
            AzureAuth::Entra(provider) => {
                let token = provider.token().await?;
                Ok(req.header("Authorization", format!("Bearer {token}")))
            }
            AzureAuth::AccountKey(credential) => {
                let mut xms: Vec<(String, String)> = vec![
                    ("x-ms-date".to_owned(), x_ms_date.to_owned()),
                    ("x-ms-version".to_owned(), SERVICE_VERSION.to_owned()),
                ];
                xms.extend(extra_xms.iter().cloned());
                // decoded_path already starts with '/'; canonical form is /account + path.
                let mut resource = format!("/{}", self.config.account) + decoded_path;
                let mut sorted_query: Vec<(String, String)> = query.to_vec();
                sorted_query.sort();
                for (name, value) in sorted_query {
                    resource.push_str(&format!("\n{name}:{value}"));
                }
                let authorization =
                    credential.authorization(method, content_length, content_type, &resource, &xms);
                for (name, value) in &xms {
                    req = req.header(name.as_str(), value);
                }
                Ok(req.header("Authorization", authorization))
            }
        }
    }

    async fn execute<F, Fut>(&self, mut make: F) -> Result<reqwest::Response, StorageError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<reqwest::RequestBuilder, StorageError>>,
    {
        let mut retry = 0u32;
        loop {
            let outcome = match make().await {
                Ok(req) => match tokio::time::timeout(self.try_timeout, req.send()).await {
                    Ok(Ok(resp)) => Ok(resp),
                    Ok(Err(err)) => {
                        if err.is_timeout() || err.is_connect() {
                            Err(unavailable())
                        } else {
                            Err(StorageError::Refused(
                                "Object storage request failed".to_owned(),
                            ))
                        }
                    }
                    Err(_elapsed) => Err(unavailable()),
                },
                Err(err) => Err(err),
            };
            match outcome {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    if status < 400 || status == 404 {
                        return Ok(resp);
                    }
                    if status == 401 || status == 403 {
                        return Err(refused_signin());
                    }
                    if !is_passing_status(status) || retry >= MAX_RETRIES {
                        if is_passing_status(status) {
                            return Err(unavailable());
                        }
                        return Err(StorageError::Refused(format!(
                            "Object storage request failed with status {status}"
                        )));
                    }
                }
                Err(err @ StorageError::Unavailable) => {
                    if retry >= MAX_RETRIES {
                        return Err(err);
                    }
                }
                Err(err) => return Err(err),
            }
            retry += 1;
            tokio::time::sleep(RETRY_BASE * (1 << (retry - 1))).await;
        }
    }

    fn ms_date() -> String {
        Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
    }

    async fn put_blob(&self, key: &str, bytes: Bytes) -> Result<(), StorageError> {
        let (url, decoded) = self.blob_url(key);
        let len = bytes.len();
        let this = self.clone();
        let resp = self
            .execute(|| {
                let this = this.clone();
                let url = url.clone();
                let decoded = decoded.clone();
                let bytes = bytes.clone();
                async move {
                    let date = Self::ms_date();
                    // An empty body gets no wire Content-Length from
                    // the HTTP stack; the header is signed, so send
                    // it (the SDK always sends it, 0 included).
                    let req = this
                        .client
                        .put(url)
                        .header("content-length", len.to_string())
                        .body(bytes);
                    this.authorize(
                        req,
                        "PUT",
                        &decoded,
                        &[],
                        Some(len),
                        None,
                        &date,
                        &[("x-ms-blob-type".to_owned(), "BlockBlob".to_owned())],
                    )
                    .await
                }
            })
            .await?;
        expect_status(resp.status().as_u16(), 201)
    }

    async fn put_block(&self, key: &str, block_id: &str, bytes: Bytes) -> Result<(), StorageError> {
        let (url, decoded) = self.blob_url(key);
        let query = vec![
            ("comp".to_owned(), "block".to_owned()),
            ("blockid".to_owned(), block_id.to_owned()),
        ];
        let url = with_query(url, &query);
        let len = bytes.len();
        let this = self.clone();
        let resp = self
            .execute(|| {
                let this = this.clone();
                let url = url.clone();
                let decoded = decoded.clone();
                let query = query.clone();
                let bytes = bytes.clone();
                async move {
                    let date = Self::ms_date();
                    let req = this.client.put(url).body(bytes);
                    this.authorize(req, "PUT", &decoded, &query, Some(len), None, &date, &[])
                        .await
                }
            })
            .await?;
        expect_status(resp.status().as_u16(), 201)
    }

    async fn put_block_list(&self, key: &str, block_ids: &[String]) -> Result<(), StorageError> {
        let (url, decoded) = self.blob_url(key);
        let query = vec![("comp".to_owned(), "blocklist".to_owned())];
        let url = with_query(url, &query);
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList><Latest>");
        for id in block_ids {
            xml.push_str(&format!("<Block><ID>{}</ID></Block>", xml_escape(id)));
        }
        xml.push_str("</Latest></BlockList>");
        let body = Bytes::from(xml);
        let len = body.len();
        let this = self.clone();
        let resp = self
            .execute(|| {
                let this = this.clone();
                let url = url.clone();
                let decoded = decoded.clone();
                let query = query.clone();
                let body = body.clone();
                async move {
                    let date = Self::ms_date();
                    let req = this
                        .client
                        .put(url)
                        .header("Content-Type", "application/xml")
                        .body(body);
                    this.authorize(
                        req,
                        "PUT",
                        &decoded,
                        &query,
                        Some(len),
                        Some("application/xml"),
                        &date,
                        &[],
                    )
                    .await
                }
            })
            .await?;
        expect_status(resp.status().as_u16(), 201)
    }

    async fn delete_one(&self, key: &str) -> Result<(), StorageError> {
        let (url, decoded) = self.blob_url(key);
        let query = vec![("deleteSnapshots".to_owned(), "include".to_owned())];
        let url = with_query(url, &query);
        let this = self.clone();
        let resp = self
            .execute(|| {
                let this = this.clone();
                let url = url.clone();
                let decoded = decoded.clone();
                let query = query.clone();
                async move {
                    let date = Self::ms_date();
                    let req = this.client.delete(url);
                    this.authorize(req, "DELETE", &decoded, &query, None, None, &date, &[])
                        .await
                }
            })
            .await?;
        let status = resp.status().as_u16();
        if status == 202 || status == 404 {
            Ok(())
        } else {
            Err(StorageError::Refused(format!(
                "Object storage request failed with status {status}"
            )))
        }
    }

    async fn list_page(
        &self,
        prefix: &str,
        marker: Option<&str>,
    ) -> Result<(Vec<StoredObject>, Option<String>), StorageError> {
        let (base, decoded) = self.container_url();
        let mut query = vec![
            ("restype".to_owned(), "container".to_owned()),
            (
                "prefix".to_owned(),
                format!("{}{prefix}", self.config.prefix),
            ),
        ];
        if let Some(marker) = marker {
            query.push(("marker".to_owned(), marker.to_owned()));
        }
        let url = with_query(base, &query);
        let this = self.clone();
        let mut resp = self
            .execute(|| {
                let this = this.clone();
                let url = url.clone();
                let decoded = decoded.clone();
                let query = query.clone();
                async move {
                    let date = Self::ms_date();
                    let req = this.client.get(url);
                    this.authorize(req, "GET", &decoded, &query, None, None, &date, &[])
                        .await
                }
            })
            .await?;
        expect_status(resp.status().as_u16(), 200)?;
        let text = read_text(&mut resp).await;
        let mut objects = Vec::new();
        for block in xml_blocks(&text, "Blob") {
            let Some(name) = xml_value(&block, "Name") else {
                continue;
            };
            if !name.starts_with(&self.config.prefix) {
                continue;
            }
            let last_modified = xml_value(&block, "LastModified")
                .and_then(|value| {
                    DateTime::parse_from_rfc3339(&value)
                        .map(|dt| dt.with_timezone(&Utc))
                        .ok()
                        .or_else(|| {
                            DateTime::parse_from_str(&value, "%a, %d %b %Y %H:%M:%S GMT")
                                .map(|dt| dt.with_timezone(&Utc))
                                .ok()
                        })
                })
                .unwrap_or_default();
            objects.push(StoredObject {
                key: name[self.config.prefix.len()..].to_owned(),
                last_modified,
            });
        }
        let next = xml_value(&text, "NextMarker").filter(|marker| !marker.is_empty());
        Ok((objects, next))
    }
}

impl ObjectStorage for AzureBlobObjectStorage {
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
                return this.put_blob(&key, Bytes::new()).await;
            };
            let Some(second) = second else {
                return this.put_blob(&key, Bytes::from(first)).await;
            };
            // Blocks are staged one after the other (T48-3);
            // ids are unique to this call, and the service
            // discards uncommitted blocks, so no cleanup.
            let upload_id = uuid_v4();
            let mut block_ids = Vec::new();
            let stage = |bytes: Vec<u8>, block_ids: &mut Vec<String>| {
                let index = block_ids.len();
                block_ids.push(base64_block_id(&upload_id, index));
                bytes
            };
            let first_bytes = stage(first, &mut block_ids);
            this.put_block(&key, &block_ids[0], Bytes::from(first_bytes))
                .await?;
            let second_bytes = stage(second, &mut block_ids);
            this.put_block(&key, &block_ids[1], Bytes::from(second_bytes))
                .await?;
            while let Some(part) = reader.next_part().await? {
                let bytes = stage(part, &mut block_ids);
                let id = block_ids.last().expect("id pushed").clone();
                this.put_block(&key, &id, Bytes::from(bytes)).await?;
            }
            this.put_block_list(&key, &block_ids).await
        })
    }

    fn get(&self, key: &str) -> super::BoxFuture<'_, Result<ByteStream, StorageError>> {
        let this = self.clone();
        let key = key.to_owned();
        Box::pin(async move {
            let (url, decoded) = this.blob_url(&key);
            let resp = this
                .execute(|| {
                    let this = this.clone();
                    let url = url.clone();
                    let decoded = decoded.clone();
                    async move {
                        let date = Self::ms_date();
                        let req = this.client.get(url);
                        this.authorize(req, "GET", &decoded, &[], None, None, &date, &[])
                            .await
                    }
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
                        let mapped = if err.is_timeout() || err.is_connect() {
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
            (
                this,
                prefix,
                None::<String>,
                std::collections::VecDeque::new(),
                false,
            ),
            |(this, prefix, mut marker, mut buffer, mut exhausted)| async move {
                if exhausted && buffer.is_empty() {
                    return None;
                }
                loop {
                    if let Some(object) = buffer.pop_front() {
                        return Some((Ok(object), (this, prefix, marker, buffer, exhausted)));
                    }
                    if exhausted {
                        return None;
                    }
                    match this.list_page(&prefix, marker.as_deref()).await {
                        Ok((objects, next)) => {
                            buffer.extend(objects);
                            exhausted = next.is_none();
                            marker = next;
                            if buffer.is_empty() && exhausted {
                                return None;
                            }
                        }
                        Err(err) => {
                            return Some((Err(err), (this, prefix, marker, buffer, true)));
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
            let mut stream = futures_util::stream::iter(keys)
                .map(|key| {
                    let this = this.clone();
                    async move { this.delete_one(&key).await }
                })
                .buffer_unordered(DELETE_CONCURRENCY);
            while let Some(result) = stream.next().await {
                result?;
            }
            Ok(())
        })
    }
}

fn with_query(url: String, query: &[(String, String)]) -> String {
    if query.is_empty() {
        url
    } else {
        format!("{url}?{}", super::sigv4::canonical_query(query))
    }
}

fn expect_status(status: u16, expected: u16) -> Result<(), StorageError> {
    if status == expected {
        Ok(())
    } else {
        Err(StorageError::Refused(format!(
            "Object storage request failed with status {status}"
        )))
    }
}

async fn read_text(resp: &mut reqwest::Response) -> String {
    let mut text = String::new();
    while let Ok(Some(bytes)) = resp.chunk().await {
        text.push_str(&String::from_utf8_lossy(&bytes));
        if text.len() > 16 * 1024 * 1024 {
            break;
        }
    }
    text
}

fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("getrandom");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn base64_block_id(upload_id: &str, index: usize) -> String {
    use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
    B64.encode(format!("{upload_id}-{index:08}"))
}
