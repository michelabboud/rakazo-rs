//! TS source: ~/projects/rakazo/packages/adapters/src/messaging/
//! messaging-delivery-status.ts (`applyMessagingOutboundStatus`,
//! `pruneStaleDeliveryReceipts`). Signed provider delivery-status
//! callbacks: merged monotonically onto the outbound row when its
//! handle is known, buffered in `messaging_delivery_receipts` while
//! the send itself is still settling (MSG-4 Q15/Q16/Q18).

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::messaging_outbound::{
    lock_delivery_handle, merge_delivery_status, normalize_delivery_status,
    outbox_status_for_delivery,
};
use crate::pg_row::column;
use crate::pg_timestamp::{optional_utc_timestamp, utc_timestamp};

/// One signed delivery-status report (`MessagingOutboundStatus`).
#[derive(Debug, Clone)]
pub struct DeliveryStatusEvent {
    pub provider: String,
    pub handle: String,
    pub status: String,
    pub transport: Option<String>,
    pub error_code: Option<String>,
}

/// How long an unmatched early receipt is kept (24 h, TS
/// `RECEIPT_RETENTION_MS`).
pub const RECEIPT_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

fn delivered_at(
    existing: Option<DateTime<Utc>>,
    state: &str,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if existing.is_some() {
        return existing;
    }
    if state == "delivered" || state == "read" {
        Some(now)
    } else {
        None
    }
}

async fn apply_once(
    pool: &PgPool,
    event: &DeliveryStatusEvent,
    incoming: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    lock_delivery_handle(&mut tx, &event.provider, &event.handle).await?;
    let now = Utc::now();
    let rows = sqlx::query(
        r#"SELECT "id", "deliveryStatus", "deliveredAt" FROM "messaging_outbound"
           WHERE "provider" = $1 AND "providerHandle" = $2"#,
    )
    .bind(&event.provider)
    .bind(&event.handle)
    .fetch_all(&mut *tx)
    .await?;
    if !rows.is_empty() {
        for row in &rows {
            let id: String = column(row, "id")?;
            let current: Option<String> = column(row, "deliveryStatus")?;
            let delivered = optional_utc_timestamp(row, "deliveredAt")?;
            let next = merge_delivery_status(current.as_deref(), incoming);
            let accepted = next == incoming;
            let transport: Option<String> = if accepted {
                event.transport.clone()
            } else {
                None
            };
            let error_code: Option<String> = if accepted && next == "failed" {
                event.error_code.clone()
            } else {
                None
            };
            let next_delivered = delivered_at(delivered, next, now);
            sqlx::query(
                r#"UPDATE "messaging_outbound"
                   SET "status" = $3, "deliveryStatus" = $4,
                       "deliveryTransport" = COALESCE($5, "deliveryTransport"),
                       "deliveryErrorCode" = COALESCE($6, "deliveryErrorCode"),
                       "deliveredAt" = $7, "updatedAt" = now()
                   WHERE "id" = $1 AND "provider" = $2"#,
            )
            .bind(&id)
            .bind(&event.provider)
            .bind(outbox_status_for_delivery(next))
            .bind(next)
            .bind(&transport)
            .bind(&error_code)
            .bind(next_delivered)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        return Ok(());
    }
    let existing = sqlx::query(
        r#"SELECT "id", "status", "occurredAt" FROM "messaging_delivery_receipts"
           WHERE "provider" = $1 AND "handle" = $2"#,
    )
    .bind(&event.provider)
    .bind(&event.handle)
    .fetch_optional(&mut *tx)
    .await?;
    match existing {
        Some(row) => {
            let id: String = column(&row, "id")?;
            let status: String = column(&row, "status")?;
            let occurred_at = utc_timestamp(&row, "occurredAt")?;
            let merged = merge_delivery_status(Some(&status), incoming);
            let accepted = merged == incoming;
            let already_delivered = status == "delivered" || status == "read";
            let next_occurred = if already_delivered {
                occurred_at
            } else if merged == "delivered" || merged == "read" {
                now
            } else {
                occurred_at
            };
            let transport: Option<String> = if accepted {
                event.transport.clone()
            } else {
                None
            };
            let error_code: Option<String> = if accepted && merged == "failed" {
                event.error_code.clone()
            } else {
                None
            };
            sqlx::query(
                r#"UPDATE "messaging_delivery_receipts"
                   SET "status" = $2,
                       "transport" = COALESCE($3, "transport"),
                       "errorCode" = COALESCE($4, "errorCode"),
                       "occurredAt" = $5, "updatedAt" = now()
                   WHERE "id" = $1"#,
            )
            .bind(&id)
            .bind(merged)
            .bind(&transport)
            .bind(&error_code)
            .bind(next_occurred)
            .execute(&mut *tx)
            .await?;
        }
        None => {
            let error_code: Option<String> = if incoming == "failed" {
                event.error_code.clone()
            } else {
                None
            };
            sqlx::query(
                r#"INSERT INTO "messaging_delivery_receipts"
                     ("id", "provider", "handle", "status", "transport", "errorCode", "occurredAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $7)"#,
            )
            .bind(crate::chat_blocks::new_id("receipt"))
            .bind(&event.provider)
            .bind(&event.handle)
            .bind(incoming)
            .bind(&event.transport)
            .bind(&error_code)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Applies one delivery-status report (Q15/Q16). Unknown status
/// words and empty provider/handle are ignored. Two first reports
/// racing on the receipt insert retry once and merge.
pub async fn apply_status(pool: &PgPool, event: &DeliveryStatusEvent) -> Result<(), sqlx::Error> {
    let Some(incoming) = normalize_delivery_status(&event.status) else {
        return Ok(());
    };
    if event.provider.is_empty() || event.handle.is_empty() {
        return Ok(());
    }
    match apply_once(pool, event, incoming).await {
        Ok(()) => Ok(()),
        Err(error) => {
            if is_unique_violation(&error) {
                apply_once(pool, event, incoming).await
            } else {
                Err(error)
            }
        }
    }
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|e| e.code())
        .is_some_and(|code| code.as_ref() == "23505")
}

/// Deletes early receipts not updated within the retention window
/// (Q18). Returns how many were pruned.
pub async fn prune_stale_receipts(pool: &PgPool, now: DateTime<Utc>) -> Result<u64, sqlx::Error> {
    let cutoff = now - chrono::Duration::milliseconds(RECEIPT_RETENTION_MS);
    let result = sqlx::query(r#"DELETE FROM "messaging_delivery_receipts" WHERE "updatedAt" < $1"#)
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivered_at_only_first_delivered_or_read() {
        let now = Utc::now();
        assert_eq!(delivered_at(None, "sent", now), None);
        assert_eq!(delivered_at(None, "delivered", now), Some(now));
        assert_eq!(delivered_at(None, "read", now), Some(now));
        let earlier = now - chrono::Duration::seconds(5);
        assert_eq!(delivered_at(Some(earlier), "read", now), Some(earlier));
    }
}
