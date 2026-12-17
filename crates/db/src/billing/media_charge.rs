//! The once-per-source media charge (BIL-3, M1).
//! TS root: `packages/db/src/billing/media-charges.ts`.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};

use super::{LedgerError, new_entry_id};

/// Charge a hosted generation once per `source`, inside
/// the caller's transaction; a repeat changes nothing.
pub async fn charge_media(
    conn: &mut PgConnection,
    organization_id: &str,
    source: &str,
    kind: &str,
    micros: i64,
) -> Result<(), LedgerError> {
    sqlx::query(
        r#"INSERT INTO media_charges (id, "organizationId", source, kind, "amountMicros")
           VALUES ($1, $2, $3, $4, $5)
           ON CONFLICT (source) DO NOTHING"#,
    )
    .bind(new_entry_id()?)
    .bind(organization_id)
    .bind(source)
    .bind(kind)
    .bind(micros)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Hosted media the organization was charged since
/// `since`, in micros; 0 when none.
pub async fn media_charged_micros(
    pool: &PgPool,
    organization_id: &str,
    since: DateTime<Utc>,
) -> Result<i64, LedgerError> {
    let total: i64 = sqlx::query_scalar(
        r#"SELECT COALESCE(SUM("amountMicros"), 0)::bigint FROM media_charges
           WHERE "organizationId" = $1 AND "createdAt" >= $2"#,
    )
    .bind(organization_id)
    .bind(since.naive_utc())
    .fetch_one(pool)
    .await?;
    Ok(total)
}
