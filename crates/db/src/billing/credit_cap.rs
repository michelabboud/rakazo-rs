//! The operator-set per-user usage cap (BIL-3, C1–C2).
//! TS root: `packages/db/src/billing/model-credit-cap.ts`.
//! The journal is trigger-written (BIL-1), so committed
//! spend reads it directly.

use sqlx::{PgConnection, PgPool};

use crate::system_tx::Isolation;

use super::{LedgerError, checked_add, new_entry_id, transact};

/// Attributed credit deltas include holds and survive
/// deletion. Legacy baselines cannot distinguish hosted
/// spend from personal-key usage, so they never count.
pub(crate) async fn committed_model_credits(
    conn: &mut PgConnection,
    user_id: &str,
) -> Result<i64, LedgerError> {
    let committed: i64 = sqlx::query_scalar(
        r#"SELECT COALESCE(-SUM("amountMicros"), 0)::bigint FROM billing_audit_events
           WHERE "userId" = $1 AND "callId" IS NOT NULL AND source LIKE 'credit:%'"#,
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(committed)
}

/// C1: lock the user row (the lock covers calls across
/// billing organizations); no cap, no check.
pub(crate) async fn enforce_model_credit_cap(
    conn: &mut PgConnection,
    user_id: &str,
    reservation_micros: i64,
) -> Result<(), LedgerError> {
    let cap: Option<Option<i64>> = sqlx::query_scalar(
        r#"SELECT "modelCreditCapMicros" FROM "user" WHERE id = $1 FOR UPDATE"#,
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(Some(cap)) = cap else {
        return Ok(());
    };
    let committed = committed_model_credits(conn, user_id).await?;
    if checked_add(committed, reservation_micros)? > cap {
        return Err(LedgerError::CapReached);
    }
    Ok(())
}

/// Where a user's cap stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelCreditCapStatus {
    pub cap_micros: Option<i64>,
    pub committed_micros: i64,
    pub remaining_micros: Option<i64>,
}

async fn cap_status_in_tx(
    conn: &mut PgConnection,
    user_id: &str,
) -> Result<ModelCreditCapStatus, LedgerError> {
    let cap: Option<i64> = sqlx::query_scalar(
        r#"SELECT "modelCreditCapMicros" FROM "user" WHERE id = $1"#,
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    let committed = committed_model_credits(conn, user_id).await?;
    let remaining = cap.map(|cap| (cap - committed).max(0));
    Ok(ModelCreditCapStatus {
        cap_micros: cap,
        committed_micros: committed,
        remaining_micros: remaining,
    })
}

/// The cap status read (TS `modelCreditCapStatus`).
pub async fn model_credit_cap_status(
    pool: &PgPool,
    user_id: &str,
) -> Result<ModelCreditCapStatus, LedgerError> {
    let user = user_id.to_owned();
    transact(
        pool,
        "read the model credit cap status",
        Isolation::ReadCommitted,
        async move |conn| cap_status_in_tx(conn, &user).await,
    )
    .await
}

/// C2: operator-only control; no user-facing mutation
/// exposes this setting. `None` removes the cap.
pub async fn set_model_credit_cap(
    pool: &PgPool,
    user_id: &str,
    cap_micros: Option<i64>,
) -> Result<ModelCreditCapStatus, LedgerError> {
    if let Some(cap) = cap_micros
        && !(0..=10_000_000_000).contains(&cap)
    {
        return Err(LedgerError::InvalidCap);
    }
    let user = user_id.to_owned();
    transact(
        pool,
        "set the model credit cap",
        Isolation::ReadCommitted,
        async move |conn| {
            sqlx::query(r#"SELECT id FROM "user" WHERE id = $1 FOR UPDATE"#)
                .bind(&user)
                .execute(&mut *conn)
                .await?;
            let previous: Option<i64> = sqlx::query_scalar(
                r#"SELECT "modelCreditCapMicros" FROM "user" WHERE id = $1"#,
            )
            .bind(&user)
            .fetch_one(&mut *conn)
            .await?;
            sqlx::query(
                r#"UPDATE "user"
                   SET "modelCreditCapMicros" = $2, "updatedAt" = CURRENT_TIMESTAMP
                   WHERE id = $1"#,
            )
            .bind(&user)
            .bind(cap_micros)
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                r#"INSERT INTO billing_audit_events (source, kind, "userId", details)
                   VALUES ($1, 'usage_cap_changed', $2, $3)"#,
            )
            .bind(format!("usage-cap:{}", new_entry_id()?))
            .bind(&user)
            .bind(serde_json::json!({
                "previousMicros": previous.map(|v| v.to_string()),
                "capMicros": cap_micros.map(|v| v.to_string()),
                "by": "operator",
            }))
            .execute(&mut *conn)
            .await?;
            cap_status_in_tx(conn, &user).await
        },
    )
    .await
}
