//! The HTTP client for member-typed model servers: resolve, check the
//! addresses, then connect to exactly those addresses. Redirects are
//! never followed; a public host goes through the operator proxy when
//! one is configured (the address check still ran first).
//!
//! TS source: `createOpenAiCompatibleFetch` and friends in
//! `runtime/pi/models/pi-openai-compatible-provider.ts`, with the
//! pinning approach of `safe_http.rs`.

use std::collections::BTreeMap;
use std::future::ready;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Client, Method, Url};

use super::endpoint::{
    assert_request_url, check_addresses, headers_carry_authorization, ip_literal,
    is_private_hostname, loopback_on_host, parse_model_headers, require_https,
    ConnectionSetupError, EndpointPolicy,
};
use crate::safe_http::ResolveHostname;

/// Default connect timeout (TS `MODEL_CONNECT_TIMEOUT_MS`).
pub const MODEL_CONNECT_TIMEOUT_MS: u64 = 30_000;

/// A request to a model server. `stream: true` means the caller owns the
/// wait for the body (MOD-11); otherwise `deadline` bounds the send.
#[derive(Clone, Debug)]
pub struct ModelHttpRequest {
    pub method: Method,
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub custom_headers: Option<BTreeMap<String, String>>,
    pub body: Option<Vec<u8>>,
    pub stream: bool,
    pub deadline: Option<Duration>,
}

/// Why a model-server request failed. Texts are fixed; no URL or header
/// value from the member reaches them.
#[derive(Debug)]
pub enum ModelHttpError {
    Setup(ConnectionSetupError),
    Timeout,
    /// The server could not be reached (fixed text).
    Unreachable,
    /// The request failed for another transport reason (fixed text).
    Failed,
}

impl ModelHttpError {
    pub fn message(&self) -> String {
        match self {
            ModelHttpError::Setup(error) => error.message().to_owned(),
            ModelHttpError::Timeout => "Model server request timed out.".to_owned(),
            ModelHttpError::Unreachable => {
                "Could not reach the model server. Check that it's running.".to_owned()
            }
            ModelHttpError::Failed => "Model server request failed.".to_owned(),
        }
    }
}

impl std::fmt::Display for ModelHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ModelHttpError {}

impl From<ConnectionSetupError> for ModelHttpError {
    fn from(error: ConnectionSetupError) -> ModelHttpError {
        ModelHttpError::Setup(error)
    }
}

/// Sends model-server requests through the endpoint policy.
#[derive(Clone)]
pub struct ModelHttp<R: ResolveHostname> {
    resolver: R,
    connect_timeout: Duration,
}

impl<R: ResolveHostname> ModelHttp<R> {
    pub fn new(resolver: R) -> ModelHttp<R> {
        let connect_timeout = std::env::var("MODEL_CONNECT_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.trim().parse::<f64>().ok())
            .filter(|value| value.is_finite() && value.fract() == 0.0 && (1_000.0..=300_000.0).contains(value))
            .map(|value| Duration::from_millis(value as u64))
            .unwrap_or_else(|| Duration::from_millis(MODEL_CONNECT_TIMEOUT_MS));
        ModelHttp {
            resolver,
            connect_timeout,
        }
    }

    /// Resolve, check the addresses, then send to exactly those addresses.
    pub async fn send(
        &self,
        policy: &EndpointPolicy,
        request: ModelHttpRequest,
    ) -> Result<reqwest::Response, ModelHttpError> {
        let url = checked_request_url(&request.url, policy)?;
        let custom_headers = match &request.custom_headers {
            Some(headers) => Some(parse_model_headers(headers)?),
            None => None,
        };
        let has_custom = custom_headers
            .as_ref()
            .is_some_and(|headers| !headers.is_empty());
        if headers_carry_authorization(&request.headers) || has_custom {
            require_https(
                &url,
                headers_carry_authorization(&request.headers),
                has_custom,
                policy,
            )?;
        }

        let hostname = url.host_str().unwrap_or("").to_owned();
        let addresses = self.resolve_checked(&url, policy).await?;

        let merged_headers = merge_headers(&request.headers, custom_headers.as_ref());
        let client = self.build_client(policy, &url, &hostname, &addresses)?;
        let mut outgoing = client.request(request.method.clone(), url.clone());
        for (name, value) in &merged_headers {
            if let Ok(value) = reqwest::header::HeaderValue::from_str(value) {
                outgoing = outgoing.header(name.as_str(), value);
            }
        }
        if let Some(body) = &request.body {
            outgoing = outgoing.body(body.clone());
        }
        let send_future = outgoing.send();
        let response = match request.deadline {
            Some(deadline) if !request.stream => {
                tokio::time::timeout(deadline, send_future).await.map_err(|_| ModelHttpError::Timeout)?
            }
            _ => send_future.await,
        };
        response.map_err(|error| {
            if error.is_connect() {
                ModelHttpError::Unreachable
            } else if error.is_timeout() {
                ModelHttpError::Timeout
            } else {
                ModelHttpError::Failed
            }
        })
    }

    async fn resolve_checked(
        &self,
        url: &Url,
        policy: &EndpointPolicy,
    ) -> Result<Vec<IpAddr>, ModelHttpError> {
        let hostname = url.host_str().unwrap_or("");
        let addresses = match ip_literal(hostname) {
            Some(ip) => vec![ip],
            None => self
                .resolver
                .resolve(hostname)
                .await
                .map_err(|_| ModelHttpError::Unreachable)?,
        };
        check_addresses(url, &addresses, policy)?;
        Ok(addresses)
    }

    fn build_client(
        &self,
        policy: &EndpointPolicy,
        url: &Url,
        hostname: &str,
        addresses: &[IpAddr],
    ) -> Result<Client, ModelHttpError> {
        let mut builder = Client::builder();
        builder = builder
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .connect_timeout(self.connect_timeout)
            .pool_max_idle_per_host(0)
            .no_gzip()
            .no_brotli()
            .no_zstd()
            .no_deflate();
        let direct = is_private_hostname(hostname, policy);
        let proxy_url = if direct {
            None
        } else {
            proxy_for_url(url)
        };
        match proxy_url {
            Some(proxy) => {
                if let Ok(proxy) = reqwest::Proxy::all(&proxy) {
                    builder = builder.proxy(proxy);
                }
            }
            None => {
                let pinned = pinned_addrs(url, addresses);
                builder = builder.dns_resolver(PinnedDns {
                    hostname: hostname.to_owned(),
                    addresses: pinned,
                });
            }
        }
        builder.build().map_err(|_| ModelHttpError::Failed)
    }
}

fn pinned_addrs(url: &Url, addresses: &[IpAddr]) -> Vec<SocketAddr> {
    let port = url
        .port()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    addresses.iter().map(|ip| SocketAddr::new(*ip, port)).collect()
}

/// The URL a request goes to: checked, loopback-rewritten when the
/// operator named a host, then checked again (E6).
fn checked_request_url(url: &Url, policy: &EndpointPolicy) -> Result<Url, ModelHttpError> {
    assert_request_url(url, policy)?;
    let rewritten = loopback_on_host(url, policy);
    assert_request_url(&rewritten, policy)?;
    Ok(rewritten)
}

fn merge_headers(
    request_headers: &[(String, String)],
    custom_headers: Option<&BTreeMap<String, String>>,
) -> Vec<(String, String)> {
    let mut merged: Vec<(String, String)> = Vec::new();
    for (name, value) in request_headers {
        if let Some(custom) = custom_headers
            && custom.keys().any(|key| key.eq_ignore_ascii_case(name))
        {
            continue;
        }
        merged.push((name.clone(), value.clone()));
    }
    if let Some(custom) = custom_headers {
        for (name, value) in custom {
            merged.push((name.clone(), value.clone()));
        }
    }
    merged
}

/// Operator proxy for a public URL, honoring `no_proxy`.
fn proxy_for_url(url: &Url) -> Option<String> {
    let read = |name: &str| std::env::var(name).ok().filter(|value| !value.trim().is_empty());
    let host = url.host_str().unwrap_or("");
    if no_proxy_matches(host) {
        return None;
    }
    match url.scheme() {
        "https" => read("https_proxy")
            .or_else(|| read("HTTPS_PROXY"))
            .or_else(|| read("all_proxy"))
            .or_else(|| read("ALL_PROXY")),
        "http" => read("http_proxy")
            .or_else(|| read("HTTP_PROXY"))
            .or_else(|| read("all_proxy"))
            .or_else(|| read("ALL_PROXY")),
        _ => None,
    }
}

fn no_proxy_matches(host: &str) -> bool {
    let Ok(list) = std::env::var("no_proxy").or_else(|_| std::env::var("NO_PROXY")) else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    list.split(',').any(|entry| {
        let entry = entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            return false;
        }
        if entry == "*" {
            return true;
        }
        let entry = entry.strip_prefix('.').unwrap_or(&entry);
        host == entry || host.ends_with(&format!(".{entry}"))
    })
}

struct PinnedDns {
    hostname: String,
    addresses: Vec<SocketAddr>,
}

impl Resolve for PinnedDns {
    fn resolve(&self, name: Name) -> Resolving {
        // Even an unexpected lookup must never fall back to system DNS.
        let result = if name.as_str().eq_ignore_ascii_case(&self.hostname) {
            Ok(Box::new(self.addresses.clone().into_iter()) as Addrs)
        } else {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "unvalidated DNS name").into())
        };
        Box::pin(ready(result))
    }
}
