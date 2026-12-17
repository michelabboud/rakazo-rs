//! Partner-sale rows (BIL-9, P1–P5 storage half): the
//! founder rule and the sale ledger that stays when the
//! organization goes. TS source:
//! `apps/api/src/billing/partner-sales.ts`.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};

use super::owners::is_owner_role;
use super::{AccountError, optional_utc_timestamp, utc_timestamp};

/// P1: a founding owner joins as signup creates the
/// organization; anyone later did not create it.
const FOUNDING_WINDOW_MS: i64 = 60_000;

/// One open (not yet refunded) partner sale row.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenSale {
    pub invoice_id: String,
    pub invoice_created_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub reported_at: Option<DateTime<Utc>>,
}

/// P1: the founding owner who came with a partner
/// click — an owner member whose user has a
/// `signupPartnerClickId`, joined less than 60 s after
/// the organization was created.
pub async fn partner_founder(
    pool: &PgPool,
    organization_id: &str,
) -> Result<Option<String>, AccountError> {
    let created_at: Option<DateTime<Utc>> = {
        let row = sqlx::query(
            r#"SELECT "createdAt" FROM organization WHERE id = $1"#,
        )
        .bind(organization_id)
        .fetch_optional(pool)
        .await?;
        match row {
            Some(row) => Some(utc_timestamp(&row, "createdAt")?),
            None => None,
        }
    };
    let Some(created_at) = created_at else {
        return Ok(None);
    };
    let rows = sqlx::query(
        r#"SELECT m."userId", m.role, m."createdAt" AS "memberCreatedAt"
             FROM "member" m
             JOIN "user" u ON u.id = m."userId"
            WHERE m."organizationId" = $1 AND u."signupPartnerClickId" IS NOT NULL
            ORDER BY m."createdAt" ASC, m."userId" ASC"#,
    )
    .bind(organization_id)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let role: String = row.try_get("role")?;
        if !is_owner_role(&role) {
            continue;
        }
        let joined = utc_timestamp(&row, "memberCreatedAt")?;
        if joined.signed_duration_since(created_at).num_milliseconds() < FOUNDING_WINDOW_MS {
            return Ok(Some(row.try_get("userId")?));
        }
    }
    Ok(None)
}

/// P2: the open sales for a billing customer.
pub async fn open_sales(
    pool: &PgPool,
    customer_id: &str,
) -> Result<Vec<OpenSale>, AccountError> {
    let rows = sqlx::query(
        r#"SELECT "invoiceId", "invoiceCreatedAt", "createdAt", "reportedAt"
             FROM partner_sales
            WHERE "customerId" = $1 AND "refundedAt" IS NULL"#,
    )
    .bind(customer_id)
    .fetch_all(pool)
    .await?;
    let mut sales = Vec::new();
    for row in rows {
        sales.push(OpenSale {
            invoice_id: row.try_get("invoiceId")?,
            invoice_created_at: utc_timestamp(&row, "invoiceCreatedAt")?,
            created_at: utc_timestamp(&row, "createdAt")?,
            reported_at: optional_utc_timestamp(&row, "reportedAt")?,
        });
    }
    Ok(sales)
}

/// P3: record reversed payments that have no sale yet
/// as already withdrawn; existing rows stay.
pub async fn insert_withdrawn_sales(
    pool: &PgPool,
    customer_id: &str,
    payments: &[(String, DateTime<Utc>)],
) -> Result<(), AccountError> {
    for (invoice_id, created_at) in payments {
        sqlx::query(
            r#"INSERT INTO partner_sales
                 ("invoiceId", "customerId", "invoiceCreatedAt", "refundedAt")
               VALUES ($1, $2, $3, clock_timestamp())
               ON CONFLICT ("invoiceId") DO NOTHING"#,
        )
        .bind(invoice_id)
        .bind(customer_id)
        .bind(super::naive(*created_at))
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// P5: insert the sale row when missing; existing rows
/// stay.
pub async fn insert_sale(
    pool: &PgPool,
    customer_id: &str,
    invoice_id: &str,
    invoice_created_at: DateTime<Utc>,
) -> Result<(), AccountError> {
    sqlx::query(
        r#"INSERT INTO partner_sales ("invoiceId", "customerId", "invoiceCreatedAt")
           VALUES ($1, $2, $3)
           ON CONFLICT ("invoiceId") DO NOTHING"#,
    )
    .bind(invoice_id)
    .bind(customer_id)
    .bind(super::naive(invoice_created_at))
    .execute(pool)
    .await?;
    Ok(())
}

/// P5: claim the send by stamping `reportedAt` while
/// the sale is neither refunded nor already reported.
/// True when this call claimed it.
pub async fn claim_sale_report(pool: &PgPool, invoice_id: &str) -> Result<bool, AccountError> {
    let updated = sqlx::query(
        r#"UPDATE partner_sales
              SET "reportedAt" = clock_timestamp()
            WHERE "invoiceId" = $1 AND "refundedAt" IS NULL AND "reportedAt" IS NULL"#,
    )
    .bind(invoice_id)
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() > 0)
}

/// P5: a failed send gives the claim back (while not
/// refunded); the next event sends again.
pub async fn unclaim_sale_report(pool: &PgPool, invoice_id: &str) -> Result<(), AccountError> {
    sqlx::query(
        r#"UPDATE partner_sales SET "reportedAt" = NULL
            WHERE "invoiceId" = $1 AND "refundedAt" IS NULL"#,
    )
    .bind(invoice_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// P4: close a sale as refunded.
pub async fn mark_sale_refunded(pool: &PgPool, invoice_id: &str) -> Result<(), AccountError> {
    sqlx::query(
        r#"UPDATE partner_sales SET "refundedAt" = clock_timestamp()
            WHERE "invoiceId" = $1"#,
    )
    .bind(invoice_id)
    .execute(pool)
    .await?;
    Ok(())
}
