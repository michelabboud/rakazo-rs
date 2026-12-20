//! Stored messaging connections (MSG-1): the read contract behind
//! `packages/adapters/src/messaging/deployment-messaging-settings.ts`
//! and `messaging-installations.ts`. The adapters crate resolves
//! deployment platforms and Slack workspace installations through
//! this trait; `rakazo-db` implements it over PostgreSQL, so neither
//! consumer depends on the other.
//!
//! The trait returns opened plaintext plus a digest of the sealed
//! stored text. The digest only ever gets compared for equality (the
//! R9 cache check in `messaging_settings`), so digesting the sealed
//! text is equivalent to TS digesting the plaintext: re-sealing or
//! rotating the secret changes the sealed text, and an unchanged row
//! keeps matching. Credential-bearing fields never print: both record
//! types write a redacting `Debug` and are never serialized.

use std::future::Future;
use std::pin::Pin;

use sha2::{Digest, Sha256};

/// One boxed store future.
pub type MessagingConnectionsFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, MessagingConnectionsError>> + Send + 'a>>;

/// Why a stored connection could not be read. Both variants carry no
/// stored value: an unreadable row and a failed store stay distinct
/// (targeted lookups surface them; bulk lookups treat unreadable as
/// absent, MSG-1 R8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MessagingConnectionsError {
    /// The row exists but its sealed text cannot be opened with this
    /// process's key (corrupt ciphertext, wrong key or record id, or
    /// a remote secret reference this reader cannot open).
    #[error("messaging connection cannot be opened")]
    Unreadable,
    /// The store itself failed (database unreachable, query failed).
    #[error("messaging connection store unavailable")]
    Unavailable,
}

/// One opened deployment connection row (`integration_provider_configs`).
/// `plaintext` is the decrypted JSON text; `ciphertext_digest` is the
/// equality key for the settings cache (see module docs).
#[derive(Clone)]
pub struct ProviderConfigRecord {
    pub plaintext: String,
    pub ciphertext_digest: String,
}

impl std::fmt::Debug for ProviderConfigRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderConfigRecord")
            .field("plaintext", &"<redacted>")
            .field("ciphertext_digest", &self.ciphertext_digest)
            .finish()
    }
}

/// One active Slack workspace installation with its opened credential
/// (`messaging_installations`). Active means R13 held at read time:
/// the bot still belongs to the installation's space and user and is
/// not archived, and the user is still a member of the space. When
/// the caller names a space, the row must also belong to it (R15);
/// both filters run in the store query, before the credential opens.
#[derive(Clone)]
pub struct MessagingInstallationRecord {
    pub id: String,
    pub provider: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub credential: String,
    pub ciphertext_digest: String,
}

impl std::fmt::Debug for MessagingInstallationRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessagingInstallationRecord")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("workspace_id", &self.workspace_id)
            .field("workspace_name", &self.workspace_name)
            .field("space_id", &self.space_id)
            .field("user_id", &self.user_id)
            .field("bot_id", &self.bot_id)
            .field("credential", &"<redacted>")
            .field("ciphertext_digest", &self.ciphertext_digest)
            .finish()
    }
}

/// One installation row without its credential, for listings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessagingInstallationSummary {
    pub id: String,
    pub provider: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
}

/// Digest of sealed stored text, used only for equality comparisons
/// by the settings cache. Never a credential: it is a one-way hash.
pub fn ciphertext_digest(sealed: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sealed.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Reads stored messaging connections. Every method reads the row
/// fresh: pause, rotation and removal in another process apply on
/// the next call without a restart (R9).
pub trait MessagingConnections: Send + Sync {
    /// The opened deployment connection for `provider`
    /// (`messaging-<provider>` row), or `None` when no row exists.
    fn provider_config<'a>(
        &'a self,
        provider: &'a str,
    ) -> MessagingConnectionsFuture<'a, Option<ProviderConfigRecord>>;

    /// The active installation `id`, already scoped to `provider`
    /// and, when the caller names one, to `space_id` (R13/R15), with
    /// its credential opened. `None` when no eligible row matches;
    /// an eligible row that cannot be opened is
    /// [`MessagingConnectionsError::Unreadable`].
    fn installation_by_id<'a>(
        &'a self,
        id: &'a str,
        provider: &'a str,
        space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>>;

    /// The active installation for (`provider`, `workspace_id`),
    /// scoped and opened as [`Self::installation_by_id`].
    fn installation_by_workspace<'a>(
        &'a self,
        provider: &'a str,
        workspace_id: &'a str,
        space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>>;

    /// Every installation row for `provider`, oldest first, without
    /// credentials and without the active filter (listings show rows
    /// whose bot was archived or whose owner left).
    fn installations<'a>(
        &'a self,
        provider: &'a str,
    ) -> MessagingConnectionsFuture<'a, Vec<MessagingInstallationSummary>>;
}
