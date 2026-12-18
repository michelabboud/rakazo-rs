//! The credential vault engine (ORG-16): items, their
//! values under the vault's key or the secret store, who
//! may use them, and the record of every use. TS sources
//! kept beside each module under
//! `packages/adapters/src/secrets/`.

pub mod access;
pub mod activity;
pub mod codes;
pub mod commands;
pub mod items;
pub mod login_fill;
pub mod page_share;
pub mod providers;
pub mod redaction;
pub mod save;
pub mod spaces;
pub mod totp;
pub mod values;

use rakazo_contracts::spaces::SettingsScope;

pub use access::{VaultItemBots, VaultItemUse};

/// The member a credential call acts for, in one Space
/// (TS `BotSecretScope`).
#[derive(Clone, Debug, Default)]
pub struct BotSecretScope {
    pub user_id: String,
    pub space_id: String,
    pub vault: Option<SettingsScope>,
    /// Set for a bot's run, which sees only the items it
    /// may use; the owner reads without one.
    pub bot_id: Option<String>,
    /// The owner's account vault as every Space that uses
    /// it sees it (owner-facing calls only).
    pub every_space: bool,
}

/// Vault refusals and their wire statuses (TS
/// `VaultItemRefusedError` family in vault-access.ts).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VaultError {
    /// BAD_REQUEST with the person's own words to fix.
    Refused(String),
    /// BAD_REQUEST, the vault already holds as many items
    /// as it may.
    Full,
    /// BAD_REQUEST, a login for the site and username is
    /// already saved.
    LoginAlreadySaved,
    /// BAD_REQUEST, the Space no longer keeps its own vault.
    SpaceVaultNotInUse,
    /// CONFLICT, the vault changed under a save.
    Retry(String),
    /// A transaction conflict: the whole save retries
    /// (bounded), then surfaces (TS
    /// `TransactionConflictError`).
    ConflictRetry(String),
    /// A create-only save found the name taken (plain
    /// error in TS; the route answers it as its own kind).
    AlreadySaved,
    /// Storage failure.
    Database(String),
}

impl VaultError {
    pub fn message(&self) -> String {
        match self {
            Self::Refused(text) => text.clone(),
            Self::Full => rakazo_contracts::bots_secrets::FULL_VAULT_ANSWER.to_string(),
            Self::LoginAlreadySaved => {
                "A login for this site and username is already saved".to_string()
            }
            Self::SpaceVaultNotInUse => "This Space uses the account vault".to_string(),
            Self::Retry(text) | Self::ConflictRetry(text) => text.clone(),
            Self::AlreadySaved => "A credential with this name is already saved".to_string(),
            Self::Database(text) => text.clone(),
        }
    }

    /// HTTP status the route layer answers (TS error codes).
    pub fn status(&self) -> u16 {
        match self {
            Self::Refused(_) | Self::Full | Self::LoginAlreadySaved | Self::SpaceVaultNotInUse => {
                400
            }
            Self::Retry(_) => 409,
            Self::ConflictRetry(_) => 500,
            Self::AlreadySaved => 500,
            Self::Database(_) => 500,
        }
    }

    pub fn is_conflict_retry(&self) -> bool {
        matches!(self, Self::ConflictRetry(_))
    }

    pub fn is_already_saved(&self) -> bool {
        matches!(self, Self::AlreadySaved)
    }
}

impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for VaultError {}

impl From<sqlx::Error> for VaultError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(format!("vault database: {error}"))
    }
}

impl From<crate::leases::LeaseError> for VaultError {
    fn from(error: crate::leases::LeaseError) -> Self {
        VaultError::Database(error.to_string())
    }
}

impl From<crate::error::DbError> for VaultError {
    fn from(error: crate::error::DbError) -> Self {
        Self::Database(format!("vault database: {error}"))
    }
}

/// "Vault changed while saving; retry" (TS `VAULT_CHANGED`).
pub const VAULT_CHANGED: &str = "Vault changed while saving; retry";
/// "This item can't be used that way" (TS `UNSUPPORTED_ACCESS`).
pub const UNSUPPORTED_ACCESS: &str = "This item can't be used that way";
/// "That name can't be used. Use another name." (TS `HIDDEN_ITEM`).
pub const HIDDEN_ITEM: &str = "That name can't be used. Use another name.";
/// The saved-login retry text (TS `SAVED_LOGIN_UNREADABLE`).
pub const SAVED_LOGIN_UNREADABLE: &str = "The saved login could not be read. Try again.";
/// How many vault values a run unlocks at once.
pub const VAULT_UNLOCK_CONCURRENCY: usize = 8;

pub type Result<T> = std::result::Result<T, VaultError>;
