//! The caller's subscription sign-ins and their sealed
//! secrets (BIL-5 L2/L3): the credential rows for one
//! member at the eligible providers, created first,
//! and the secret ciphertexts those rows name, scoped
//! to the caller with no space. Two reads; the handler
//! opens secrets and calls providers without holding a
//! connection.

use std::collections::HashMap;

use sqlx::{PgPool, Row};

use crate::error::Result;

/// One `user_model_credentials` row (the fields the
/// plan-limits answer needs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanLimitCredentialRow {
    pub id: String,
    pub provider: String,
    pub label: String,
    pub secret_id: String,
}

/// The caller's credentials at `providers`, created
/// first (L2).
pub async fn plan_limit_credentials(
    pool: &PgPool,
    user_id: &str,
    providers: &[String],
) -> Result<Vec<PlanLimitCredentialRow>> {
    if providers.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"SELECT id, provider, label, "secretId" FROM user_model_credentials
           WHERE "userId" = $1 AND provider = ANY($2)
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(user_id)
    .bind(providers)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| PlanLimitCredentialRow {
            id: row.get("id"),
            provider: row.get("provider"),
            label: row.get("label"),
            secret_id: row.get("secretId"),
        })
        .collect())
}

/// Ciphertexts by secret id, restricted to secrets
/// belonging to the caller with no space (L3).
pub async fn plan_limit_secret_ciphertexts(
    pool: &PgPool,
    user_id: &str,
    secret_ids: &[String],
) -> Result<HashMap<String, String>> {
    if secret_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        r#"SELECT id, ciphertext FROM secrets
           WHERE id = ANY($1) AND "userId" = $2 AND "spaceId" IS NULL"#,
    )
    .bind(secret_ids)
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            (
                row.get::<String, _>("id"),
                row.get::<String, _>("ciphertext"),
            )
        })
        .collect())
}
