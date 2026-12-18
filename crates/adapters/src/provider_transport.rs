//! The reqwest credential-provider transport (ORG-25,
//! Q2): no redirect is followed, 10 seconds for
//! everything, and the answer is read only up to one
//! byte past the 65,536-byte cap. Only an origin the
//! operator named reaches here (O3); this transport
//! does not run the SSRF guard.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use rakazo_core::provider_transport::{
    ProviderResponse, ProviderTransport, SignedProviderRequest, TransportError,
};

/// The protocol answer cap (Q2).
pub const RESPONSE_MAX_BYTES: usize = 65_536;
/// The whole-call limit (Q2).
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// Sends provider requests with reqwest.
#[derive(Clone, Default)]
pub struct ReqwestProviderTransport {
    client: reqwest::Client,
}

impl ReqwestProviderTransport {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            .build()
            .unwrap_or_default();
        Self { client }
    }
}

async fn cancelled_loop(cancelled: &AtomicBool) {
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn send_inner(
    client: &reqwest::Client,
    request: SignedProviderRequest,
) -> Result<ProviderResponse, TransportError> {
    let mut builder = match request.method.as_str() {
        "GET" => client.get(&request.url),
        "POST" => client.post(&request.url).body(request.body.clone()),
        _ => return Err(TransportError::Failed),
    };
    for (name, value) in &request.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let response = builder.send().await.map_err(|_| TransportError::Failed)?;
    let status = response.status().as_u16();
    let signature = response
        .headers()
        .get("x-ecp-sig")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let mut body: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| TransportError::Failed)?;
        let room = (RESPONSE_MAX_BYTES + 1).saturating_sub(body.len());
        if room == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if body.len() > RESPONSE_MAX_BYTES {
            break;
        }
    }
    Ok(ProviderResponse {
        status,
        signature,
        body,
    })
}

impl ProviderTransport for ReqwestProviderTransport {
    fn send<'a>(
        &'a self,
        request: SignedProviderRequest,
        cancelled: &'a AtomicBool,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, TransportError>> + Send + 'a>> {
        Box::pin(async move {
            if cancelled.load(Ordering::SeqCst) {
                return Err(TransportError::Cancelled);
            }
            tokio::select! {
                biased;
                _ = cancelled_loop(cancelled) => Err(TransportError::Cancelled),
                result = send_inner(&self.client, request) => result,
            }
        })
    }
}
