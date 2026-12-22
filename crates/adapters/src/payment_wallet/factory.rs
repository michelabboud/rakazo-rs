//! Which wallet provider this deployment runs
//! (BIL-16 W1): `PAYMENT_WALLET_PROVIDER` trimmed and
//! lowercased, `link` or `emulator`; anything else is
//! none, so the API still boots and purchase tools
//! stay hidden. The live `link` provider is not
//! built (its packages are not in the repository):
//! it logs one clear warning and behaves as none.
//! TS root: `payment-wallet-factory.ts`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rakazo_core::payment_wallet::WalletProvider;

use super::emulator::EmulatorWalletProvider;

/// The resolved provider kind from the environment
/// value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    None,
    Link,
    Emulator,
}

/// Resolve the raw `PAYMENT_WALLET_PROVIDER` value.
pub fn resolve_provider_kind(value: Option<&str>) -> ProviderKind {
    match value.map(|v| v.trim().to_lowercase()).as_deref() {
        Some("link") => ProviderKind::Link,
        Some("emulator") => ProviderKind::Emulator,
        _ => ProviderKind::None,
    }
}

static LINK_WARNED: AtomicBool = AtomicBool::new(false);

/// Build the configured provider, if any. `link`
/// warns once and behaves as none until its package
/// lands.
pub fn provider_from_env() -> Option<Arc<dyn WalletProvider>> {
    let value = std::env::var("PAYMENT_WALLET_PROVIDER").ok();
    provider_from_value(value.as_deref())
}

/// Build the provider for one raw environment value
/// (tests pass their own).
pub fn provider_from_value(value: Option<&str>) -> Option<Arc<dyn WalletProvider>> {
    match resolve_provider_kind(value) {
        ProviderKind::Emulator => Some(Arc::new(EmulatorWalletProvider::new())),
        ProviderKind::Link => {
            if !LINK_WARNED.swap(true, Ordering::SeqCst) {
                tracing::warn!(
                    "PAYMENT_WALLET_PROVIDER=link is not built in this deployment; \
                     behaving as no wallet provider"
                );
            }
            None
        }
        ProviderKind::None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_resolution() {
        assert_eq!(resolve_provider_kind(None), ProviderKind::None);
        assert_eq!(resolve_provider_kind(Some("")), ProviderKind::None);
        assert_eq!(resolve_provider_kind(Some("bogus")), ProviderKind::None);
        assert_eq!(resolve_provider_kind(Some(" link ")), ProviderKind::Link);
        assert_eq!(resolve_provider_kind(Some("EMULATOR")), ProviderKind::Emulator);
        assert!(provider_from_value(Some("emulator")).is_some());
        assert!(provider_from_value(Some("link")).is_none());
        assert!(provider_from_value(None).is_none());
    }
}
