//! Password-manager connections (ORG-25): the ECP1
//! client, the allowed origins, the sealed store rows
//! and forgetting a connection's mirrored logins.
//! ORG-29 adds the catalog read, the mirror and the
//! provider logins themselves.

pub mod catalog;
pub mod client;
pub mod forget;
pub mod logins;
pub mod mirror;
pub mod origins;
pub mod store;

use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::provider_transport::ProviderTransport;
use sqlx::PgPool;

use crate::secrets::store::SecretStore;

/// What the provider engine runs on: the pool and
/// secret store, the vault key ring, the transport to
/// the providers, and the deployment's allowed origins
/// setting read once at start.
#[derive(Clone)]
pub struct ProviderDeps {
    pub pool: PgPool,
    pub store: Arc<SecretStore>,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub transport: Arc<dyn ProviderTransport>,
    pub origins_setting: String,
}

impl ProviderDeps {
    pub fn origins_for(&self, user_id: &str) -> Vec<String> {
        origins::origins_for(user_id, &self.origins_setting)
    }
}

pub use catalog::{CatalogError, fetch_provider_catalog, parse_provider_catalog};
pub use client::{Pairing, PayloadSpec, ProviderCall, ProviderCallError, call};
pub use forget::forget_connection_logins;
pub use logins::{ProviderLoginRow, find_provider_login, save_provider_login};
pub use mirror::{mirror_provider_logins, refresh_provider_logins};
pub use origins::{origins_for, origins_setting_from_env};
pub use store::{
    ProviderStoreError, StoredCatalog, StoredConnection, catalog_kind, catalog_key_id,
    connection_key, connection_kind, create_connection, delete_provider_rows, list_connections,
    load_catalog, load_connection, load_mirror_mark, mirror_kind, save_catalog,
    save_catalog_failure, save_connection, save_mirror_mark,
};
