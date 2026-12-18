//! Password-manager connections (ORG-25): the ECP1
//! client, the allowed origins, the sealed store rows
//! and forgetting a connection's mirrored logins.

pub mod client;
pub mod forget;
pub mod origins;
pub mod store;

pub use client::{Pairing, PayloadSpec, ProviderCall, ProviderCallError, call};
pub use forget::forget_connection_logins;
pub use origins::{origins_for, origins_setting_from_env};
pub use store::{
    ProviderStoreError, StoredCatalog, StoredConnection, catalog_kind, catalog_key_id,
    connection_key, connection_kind, create_connection, delete_provider_rows, list_connections,
    load_catalog, load_connection, load_mirror_mark, mirror_kind, save_catalog,
    save_catalog_failure, save_connection, save_mirror_mark,
};
