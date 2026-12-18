//! The transport a credential-provider call rides on
//! (ORG-25): the trait lives in core because adapters
//! depends on core but not on auth or db. A request is
//! already signed by the caller; the transport only
//! carries it (Q1/Q2 live with the implementation).

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;

/// One signed provider request, ready to send.
#[derive(Clone, Debug)]
pub struct SignedProviderRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// What the provider answered.
#[derive(Clone, Debug)]
pub struct ProviderResponse {
    pub status: u16,
    /// The `x-ecp-sig` header, when sent.
    pub signature: Option<String>,
    /// At most one byte past the protocol cap when the
    /// answer ran long, so the caller can refuse it
    /// without the transport holding it all.
    pub body: Vec<u8>,
}

/// Why a send produced no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// Network failure, timeout, or an unreadable answer.
    Failed,
    /// The caller cancelled while sending.
    Cancelled,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransportError::Failed => f.write_str("provider transport failed"),
            TransportError::Cancelled => f.write_str("provider request cancelled"),
        }
    }
}

impl std::error::Error for TransportError {}

/// Sends signed provider requests. Implementations
/// follow no redirects and bound the whole call.
pub trait ProviderTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        request: SignedProviderRequest,
        cancelled: &'a AtomicBool,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, TransportError>> + Send + 'a>>;
}
