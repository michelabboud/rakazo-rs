//! Deployment settings (BIL-9, U4): the single
//! `deployment_settings` row recording whether model
//! credits are enabled for this deployment.

use sqlx::PgPool;

use super::AccountError;

/// Whether the deployment sells model credits; a
/// missing settings row reads as off (A1).
pub async fn model_credits_enabled(pool: &PgPool) -> Result<bool, AccountError> {
    let enabled: Option<bool> = sqlx::query_scalar(
        r#"SELECT "modelCreditsEnabled" FROM deployment_settings WHERE id = 'default'"#,
    )
    .fetch_optional(pool)
    .await?
    .flatten();
    Ok(enabled == Some(true))
}

/// U4: upsert the `default` row with the provider's
/// model-credit capability (false when billing is off).
pub async fn upsert_deployment_settings(
    pool: &PgPool,
    model_credits_enabled: bool,
) -> Result<(), AccountError> {
    sqlx::query(
        r#"INSERT INTO deployment_settings (id, "modelCreditsEnabled", "updatedAt")
           VALUES ('default', $1, clock_timestamp())
           ON CONFLICT (id) DO UPDATE
             SET "modelCreditsEnabled" = EXCLUDED."modelCreditsEnabled",
                 "updatedAt" = clock_timestamp()"#,
    )
    .bind(model_credits_enabled)
    .execute(pool)
    .await?;
    Ok(())
}
