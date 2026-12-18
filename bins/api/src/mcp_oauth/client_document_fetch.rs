//! The bounded metadata-document fetcher (CON-31 F1–F3): safe_http
//! with a 5 s deadline, no redirects, a 5120-byte cap applied by the
//! caller, and the 16-lookup DNS capacity. CON-32 reuses it for
//! client key lists.

use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{
    Arc, LazyLock,
    atomic::{AtomicBool, Ordering},
};

use tokio::sync::Semaphore;

use rakazo_adapters::safe_http::{
    ResolveHostname, SafeHttpOptions, SafeHttpRequest, SystemResolver, fetch_safe_http_request,
};

// ---------------------------------------------------------------------------
// The fetcher (F1–F3)
// ---------------------------------------------------------------------------

/// One bounded document fetch (CON-32 reuses it for key lists).
pub trait DocumentFetcher: Send + Sync {
    fn get<'a>(
        &'a self,
        url: &'a str,
        headers: &'a [(String, String)],
        max_bytes: usize,
    ) -> Pin<Box<dyn Future<Output = Result<DocumentResponse, FetchProblem>> + Send + 'a>>;
}

#[derive(Clone, Debug)]
pub struct DocumentResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub truncated: bool,
}

impl DocumentResponse {
    /// First value for a (lowercase) header name, repeats joined as
    /// the fetch `Headers.get` presents them.
    pub fn header(&self, name: &str) -> Option<String> {
        let mut found: Vec<&str> = self
            .headers
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect();
        if found.is_empty() {
            return None;
        }
        if found.len() == 1 {
            return Some(found.remove(0).to_string());
        }
        Some(found.join(", "))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchProblem {
    TimedOut,
    Busy,
    Failed,
}

static ALL_PORTS: LazyLock<Vec<u16>> = LazyLock::new(|| (1..=u16::MAX).collect());

static DNS_PERMITS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(16)));

struct CountingResolver {
    inner: SystemResolver,
    permits: Arc<Semaphore>,
    busy: Arc<AtomicBool>,
}

impl ResolveHostname for CountingResolver {
    async fn resolve(&self, hostname: &str) -> io::Result<Vec<IpAddr>> {
        let Some(_permit) = self.permits.clone().try_acquire_owned().ok() else {
            self.busy.store(true, Ordering::SeqCst);
            return Err(io::Error::other("metadata DNS lookup limit exceeded"));
        };
        self.inner.resolve(hostname).await
    }
}

/// The production fetcher: safe_http with a 5 s deadline, no
/// redirects, and the 16-lookup DNS capacity (F3).
pub struct SafeHttpDocumentFetcher;

impl DocumentFetcher for SafeHttpDocumentFetcher {
    fn get<'a>(
        &'a self,
        url: &'a str,
        headers: &'a [(String, String)],
        max_bytes: usize,
    ) -> Pin<Box<dyn Future<Output = Result<DocumentResponse, FetchProblem>> + Send + 'a>> {
        Box::pin(async move {
            let mut header_map = reqwest::header::HeaderMap::new();
            for (name, value) in headers {
                let Ok(name) = reqwest::header::HeaderName::try_from(name.as_str()) else {
                    return Err(FetchProblem::Failed);
                };
                let Ok(value) = reqwest::header::HeaderValue::try_from(value.as_str()) else {
                    return Err(FetchProblem::Failed);
                };
                header_map.append(name, value);
            }
            let busy = Arc::new(AtomicBool::new(false));
            let resolver = CountingResolver {
                inner: SystemResolver,
                permits: DNS_PERMITS.clone(),
                busy: busy.clone(),
            };
            let result = fetch_safe_http_request(
                url,
                SafeHttpRequest {
                    method: reqwest::Method::GET,
                    headers: header_map,
                    body: None,
                },
                SafeHttpOptions {
                    allowed_ports: &ALL_PORTS,
                    timeout: std::time::Duration::from_secs(5),
                    max_response_bytes: max_bytes,
                },
                &resolver,
            )
            .await;
            match result {
                Ok(response) => Ok(DocumentResponse {
                    status: response.status.as_u16(),
                    headers: response.headers,
                    body: response.body,
                    truncated: response.truncated,
                }),
                Err(rakazo_adapters::safe_http::SafeHttpError::DeadlineElapsed) => {
                    Err(FetchProblem::TimedOut)
                }
                Err(rakazo_adapters::safe_http::SafeHttpError::LookupFailed)
                    if busy.load(Ordering::SeqCst) =>
                {
                    Err(FetchProblem::Busy)
                }
                Err(_) => Err(FetchProblem::Failed),
            }
        })
    }
}


