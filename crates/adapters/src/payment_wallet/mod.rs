//! Wallet providers (BIL-16): the offline emulator
//! and the environment factory. The contract is in
//! `rakazo_core::payment_wallet`; the stored-wallet
//! service is in `rakazo_db::payment_wallets`.

pub mod emulator;
pub mod factory;

pub use emulator::{EMULATOR_DENY_ABOVE, EmulatorWalletProvider};
pub use factory::{ProviderKind, provider_from_env, provider_from_value, resolve_provider_kind};
