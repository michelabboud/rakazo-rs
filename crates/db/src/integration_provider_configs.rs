//! Saved integration-provider credentials (CON-10):
//! one sealed row per provider id. The ciphertext is
//! opened by the settings layer; this module only reads
//! and lists rows. TS `integrationProviderConfig` model.

use sqlx::PgPool;

use crate::error::Result;

/// The provider ids this build knows, in contract order
/// (TS `INTEGRATION_PROVIDER_IDS`).
pub const INTEGRATION_PROVIDER_IDS: [&str; 3] = ["composio", "pipedream", "digitalocean"];

/// Whether this build has an integration provider with
/// that id (TS `has`).
pub fn has(id: &str) -> bool {
    INTEGRATION_PROVIDER_IDS.contains(&id)
}

/// The stored ciphertext for one provider, when saved.
pub async fn read_ciphertext(pool: &PgPool, id: &str) -> Result<Option<String>> {
    let row = sqlx::query_scalar("SELECT ciphertext FROM integration_provider_configs WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Whether a saved row exists for the provider.
pub async fn exists(pool: &PgPool, id: &str) -> Result<bool> {
    Ok(read_ciphertext(pool, id).await?.is_some())
}

/// Every saved provider id (TS `configuredIds`' saved half).
pub async fn saved_ids(pool: &PgPool) -> Result<Vec<String>> {
    let rows: Vec<String> = sqlx::query_scalar("SELECT id FROM integration_provider_configs")
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_ids_order() {
        assert_eq!(
            INTEGRATION_PROVIDER_IDS,
            ["composio", "pipedream", "digitalocean"]
        );
        assert!(has("composio"));
        assert!(!has("acme"));
    }
}
