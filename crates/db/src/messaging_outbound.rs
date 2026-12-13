//! TS source: ~/projects/rakazo/packages/adapters/src/messaging/
//! messaging-outbound-queue.ts (`MessagingOutboundQueue`) and
//! messaging-delivery-status.ts (early-receipt merge). Durable outbound
//! rows: recorded with a backup `messaging.send` job in one transaction,
//! claimed per conversation lane under the lane lock exactly like TS
//! (`sent` + null handle + `claimedAt` = in flight), settled by
//! compare-and-set on the claim timestamp.

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::{PgPool, Postgres, postgres::PgRow};

use crate::pg_row::column;
use crate::pg_timestamp::{optional_utc_timestamp, utc_timestamp};
use crate::queue::ENQUEUE_JOB_SQL;

/// How long one send may take, file upload included (TS constant).
pub const SEND_TIMEOUT_MS: i64 = 60_000;
/// When a claimed send counts as dead and its backup job may send again.
pub const SEND_STALE_MS: i64 = 2 * SEND_TIMEOUT_MS;
/// When a recorded message's backup job is due (+30s past stale).
pub const SEND_BACKUP_MS: i64 = SEND_STALE_MS + 30_000;
/// How soon a message held behind the sendblue cap checks again.
pub const DM_CAP_RECHECK_MS: i64 = 15 * 60_000;
/// Vendor consecutive-outbound DM cap margin (sendblue).
pub const DM_OUTBOUND_CAP: i64 = 140;
/// Tries of one outgoing message's backup job before it is declared lost.
pub const SEND_MAX_ATTEMPTS: i32 = 5;

const CLAIM_RECHECK_MS: i64 = 5_000;
const WAITING: [&str; 2] = ["pending", "retry"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundRow {
    pub id: String,
    pub idempotency_key: String,
    pub kind: String,
    pub identity_id: Option<String>,
    pub thread_id: Option<String>,
    pub body: String,
    pub status: String,
    pub provider_handle: Option<String>,
    pub source_message_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl OutboundRow {
    pub fn is_waiting(&self) -> bool {
        WAITING.contains(&self.status.as_str())
    }
    /// TS `IN_FLIGHT`: claimed by a sender whose handle is not recorded yet.
    pub fn is_in_flight(&self) -> bool {
        self.status == "sent" && self.provider_handle.is_none()
    }
}

/// One conversation's queue: a person's DMs or one provider thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lane {
    Dm(String),
    Thread(String),
}

impl Lane {
    pub fn of(row: &OutboundRow) -> Option<Lane> {
        if let Some(id) = &row.identity_id {
            Some(Lane::Dm(id.clone()))
        } else {
            row.thread_id.as_ref().map(|t| Lane::Thread(t.clone()))
        }
    }
    fn key(&self) -> String {
        match self {
            Lane::Dm(id) => format!("dm:{id}"),
            Lane::Thread(id) => format!("thread:{id}"),
        }
    }
    fn where_sql(&self) -> (&'static str, String) {
        match self {
            Lane::Dm(id) => ("\"identityId\" = $1", id.clone()),
            Lane::Thread(id) => ("\"identityId\" IS NULL AND \"threadId\" = $1", id.clone()),
        }
    }
}

/// A row to record (`OutboundRow` minus `createdAt`, which `record_in`
/// assigns after the lane's newest committed row).
#[derive(Debug, Clone)]
pub struct NewOutboundRow {
    pub id: String,
    pub idempotency_key: String,
    pub kind: String,
    pub identity_id: Option<String>,
    pub thread_id: Option<String>,
    pub body: String,
    pub source_message_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct IdentityRow {
    pub id: String,
    pub provider: String,
    pub address: String,
    pub dm_thread_id: Option<String>,
    pub user_id: String,
    pub space_id: String,
    pub last_inbound_at: Option<DateTime<Utc>>,
    pub outbound_since_inbound: i64,
}

pub enum ClaimOutcome {
    Empty,
    Blocked { retry_at: DateTime<Utc> },
    Claimed { row: Box<OutboundRow>, claimed_at: DateTime<Utc> },
}

pub struct MessagingOutboundRepository {
    pool: PgPool,
}

fn row_from(r: &PgRow) -> Result<OutboundRow, sqlx::Error> {
    optional_utc_timestamp(r, "claimedAt")?;
    Ok(OutboundRow {
        id: column(r, "id")?,
        idempotency_key: column(r, "idempotencyKey")?,
        kind: column(r, "kind")?,
        identity_id: column(r, "identityId")?,
        thread_id: column(r, "threadId")?,
        body: column(r, "body")?,
        status: column(r, "status")?,
        provider_handle: column(r, "providerHandle")?,
        source_message_id: column(r, "sourceMessageId")?,
        created_at: utc_timestamp(r, "createdAt")?,
        updated_at: utc_timestamp(r, "updatedAt")?,
    })
}

fn identity_from(r: &PgRow) -> Result<IdentityRow, sqlx::Error> {
    Ok(IdentityRow {
        id: column(r, "id")?,
        provider: column(r, "provider")?,
        address: column(r, "address")?,
        dm_thread_id: column(r, "dmThreadId")?,
        user_id: column(r, "userId")?,
        space_id: column(r, "spaceId")?,
        last_inbound_at: optional_utc_timestamp(r, "lastInboundAt")?,
        outbound_since_inbound: i64::from(column::<i32>(r, "outboundSinceInbound")?),
    })
}

const LANE_ROW_COLUMNS: &str = r#"SELECT "id", "idempotencyKey", "kind", "identityId", "threadId",
  "body", "status", "providerHandle", "sourceMessageId", "createdAt", "updatedAt", "claimedAt"
  FROM "messaging_outbound""#;

async fn first_readable(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    statement: &str,
    lane_value: &str,
    own_row_id: Option<&str>,
    stale_before: Option<DateTime<Utc>>,
    skipped: &mut Vec<String>,
) -> Result<Option<OutboundRow>, sqlx::Error> {
    loop {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(statement)).bind(lane_value);
        if let Some(stale_before) = stale_before {
            query = query.bind(stale_before);
        }
        let row = query.bind(own_row_id).bind(&*skipped).fetch_optional(&mut **tx).await?;
        let Some(row) = row else {
            return Ok(None);
        };
        match row_from(&row) {
            Ok(row) => return Ok(Some(row)),
            Err(_) => {
                let id: String = column(&row, "id")?;
                log_unreadable_outbound(&id);
                skipped.push(id);
            }
        }
    }
}

pub fn log_unreadable_outbound(id: &str) {
    tracing::warn!(class = "unreadable_outbound", outbound_id = %id);
}

/// TS `messagingSendJobKey`.
pub fn send_job_key(outbound_id: &str) -> String {
    format!("messaging.send:{outbound_id}")
}

impl MessagingOutboundRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn load_row(&self, id: &str) -> Result<Option<OutboundRow>, sqlx::Error> {
        let sql = format!("{LANE_ROW_COLUMNS} WHERE \"id\" = $1");
        let r = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        r.as_ref().map(row_from).transpose()
    }

    pub async fn id_by_idempotency_key(
        &self,
        key: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let id: Option<String> =
            sqlx::query_scalar(r#"SELECT "id" FROM "messaging_outbound" WHERE "idempotencyKey" = $1"#)
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;
        Ok(id)
    }

    /// The bot's linked identity for one person (TS
    /// `botId_userId` unique lookup in `recordDirectRun`).
    pub async fn load_identity_by_bot_user(
        &self,
        bot_id: &str,
        user_id: &str,
    ) -> Result<Option<IdentityRow>, sqlx::Error> {
        let r = sqlx::query(
            r#"SELECT "id", "provider", "address", "dmThreadId", "userId", "spaceId",
                      "lastInboundAt", "outboundSinceInbound"
               FROM "messaging_identities" WHERE "botId" = $1 AND "userId" = $2"#,
        )
        .bind(bot_id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        r.as_ref().map(identity_from).transpose()
    }

    pub async fn load_identity(&self, id: &str) -> Result<Option<IdentityRow>, sqlx::Error> {
        let r = sqlx::query(
            r#"SELECT "id", "provider", "address", "dmThreadId", "userId", "spaceId",
                      "lastInboundAt", "outboundSinceInbound"
               FROM "messaging_identities" WHERE "id" = $1"#,
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        r.as_ref().map(identity_from).transpose()
    }

    pub async fn space_paused(&self, space_id: &str) -> Result<bool, sqlx::Error> {
        let paused: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM "spaces" WHERE "id" = $1 AND "pausedAt" IS NOT NULL)"#,
        )
        .bind(space_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(paused)
    }

    pub async fn account_deactivated(&self, user_id: &str) -> Result<bool, sqlx::Error> {
        let gone: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM "user" WHERE "id" = $1 AND "deactivatedAt" IS NOT NULL)"#,
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(gone)
    }

    /// The thread owner's user id for a source message (group/intro
    /// deactivated-author check).
    pub async fn source_thread_user(&self, message_id: &str) -> Result<Option<String>, sqlx::Error> {
        let user: Option<String> = sqlx::query_scalar(
            r#"SELECT t."userId" FROM "messages" m JOIN "threads" t ON t."id" = m."threadId"
               WHERE m."id" = $1"#,
        )
        .bind(message_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(user)
    }

    /// Records rows for one conversation in the caller's transaction
    /// (TS `recordIn`): under the lane lock every writer takes positions
    /// after the newest committed row; duplicate idempotency keys are
    /// skipped; each inserted row gets its backup job due at
    /// `now + SEND_BACKUP_MS`. `replace` deletes rows left under the same
    /// keys by a previous cycle first.
    pub async fn record_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        lane: &Lane,
        rows: &[NewOutboundRow],
        replace: bool,
    ) -> Result<Vec<String>, sqlx::Error> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        lock_lane(tx, lane).await?;
        if replace {
            let keys: Vec<&str> = rows.iter().map(|r| r.idempotency_key.as_str()).collect();
            sqlx::query(r#"DELETE FROM "messaging_outbound" WHERE "idempotencyKey" = ANY($1)"#)
                .bind(&keys)
                .execute(&mut **tx)
                .await?;
        }
        let (where_sql, lane_value) = lane.where_sql();
        let latest_sql = format!(
            r#"SELECT MAX("createdAt") AS latest FROM "messaging_outbound" WHERE {where_sql}"#
        );
        let newest = sqlx::query(sqlx::AssertSqlSafe(latest_sql.as_str()))
            .bind(&lane_value)
            .fetch_one(&mut **tx)
            .await?;
        let now = Utc::now();
        let base = match optional_utc_timestamp(&newest, "latest")? {
            Some(latest) => std::cmp::max(now, next_slot(latest, 1)?),
            None => now,
        };
        let backup_at = now + chrono::Duration::milliseconds(SEND_BACKUP_MS);
        let mut created_ids = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let created_at = next_slot(base, index as i64)?;
            let inserted: Option<String> = sqlx::query_scalar(
                r#"INSERT INTO "messaging_outbound"
                     ("id", "idempotencyKey", "kind", "identityId", "threadId", "body",
                      "status", "sourceMessageId", "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7, $8, $8)
                   ON CONFLICT ("idempotencyKey") DO NOTHING RETURNING "id""#,
            )
            .bind(&row.id)
            .bind(&row.idempotency_key)
            .bind(&row.kind)
            .bind(&row.identity_id)
            .bind(&row.thread_id)
            .bind(&row.body)
            .bind(&row.source_message_id)
            .bind(created_at)
            .fetch_optional(&mut **tx)
            .await?;
            if let Some(id) = inserted {
                enqueue_send_job(&mut **tx, &id, backup_at).await?;
                created_ids.push(id);
            }
        }
        Ok(created_ids)
    }

    /// Claims the lane's head for this drain (TS `claimHead`): any send
    /// in flight holds the conversation; a `pending` head may be claimed
    /// by anyone, a `retry` head belongs to its backup job, and this
    /// drain's own in-flight row may be reclaimed by its own job.
    pub async fn claim_head(
        &self,
        lane: &Lane,
        own_row_id: Option<&str>,
    ) -> Result<ClaimOutcome, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        lock_lane(&mut tx, lane).await?;
        let now = Utc::now();
        let stale_before = now - chrono::Duration::milliseconds(SEND_STALE_MS);
        let (where_sql, lane_value) = lane.where_sql();

        // Another sender's live claim blocks the lane if its row can be read.
        let in_flight_sql = format!(
            r#"{LANE_ROW_COLUMNS}
               WHERE {where_sql} AND "status" = 'sent' AND "providerHandle" IS NULL
                 AND ("updatedAt" > $2 OR ("claimedAt" IS NOT NULL AND ($3::text IS NULL OR id <> $3)))
                 AND id <> ALL($4::text[])
               ORDER BY "updatedAt" DESC, id LIMIT 1"#
        );
        let mut skipped = Vec::new();
        let in_flight = first_readable(
            &mut tx, &in_flight_sql, &lane_value, own_row_id, Some(stale_before), &mut skipped,
        ).await?;
        if let Some(row) = in_flight {
            let stale_at = next_slot(row.updated_at, SEND_STALE_MS)?;
            let retry_at = if stale_at > now {
                next_slot(stale_at, CLAIM_RECHECK_MS)?
            } else {
                next_slot(now, SEND_BACKUP_MS)?
            };
            tx.rollback().await?;
            return Ok(ClaimOutcome::Blocked { retry_at });
        }

        let head_sql = format!(
            r#"{LANE_ROW_COLUMNS}
               WHERE {where_sql}
                 AND ("status" IN ('pending', 'retry')
                      OR ("id" = $2 AND "status" = 'sent' AND "providerHandle" IS NULL))
                 AND id <> ALL($3::text[])
               ORDER BY "createdAt" ASC, "id" ASC LIMIT 1"#
        );
        let head = first_readable(
            &mut tx, &head_sql, &lane_value, own_row_id, None, &mut skipped,
        ).await?;
        let Some(head) = head else {
            tx.rollback().await?;
            return Ok(ClaimOutcome::Empty);
        };
        let mine = own_row_id == Some(head.id.as_str());
        if head.status != "pending" && !mine {
            tx.rollback().await?;
            return Ok(ClaimOutcome::Blocked {
                retry_at: now + chrono::Duration::milliseconds(SEND_BACKUP_MS),
            });
        }
        // Settlement must compare the value stored at this column's precision.
        let claimed = sqlx::query(
            r#"UPDATE "messaging_outbound"
               SET "status" = 'sent', "updatedAt" = $3, "claimedAt" = $3
               WHERE "id" = $1 AND "status" = $2 AND "providerHandle" IS NULL AND "updatedAt" = $4
               RETURNING "updatedAt""#,
        )
        .bind(&head.id)
        .bind(&head.status)
        .bind(now)
        .bind(head.updated_at)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(claimed) = claimed else {
            tx.rollback().await?;
            return Ok(ClaimOutcome::Blocked { retry_at: next_slot(now, CLAIM_RECHECK_MS)? });
        };
        let claimed_at = utc_timestamp(&claimed, "updatedAt")?;
        tx.commit().await?;
        Ok(ClaimOutcome::Claimed { row: Box::new(head), claimed_at })
    }

    /// Settles a row that went out, merging any early signed receipt for
    /// `(provider, handle)` buffered before the handle was recorded
    /// (TS `finish` sent branch). False when the claim was taken over.
    pub async fn finish_sent(
        &self,
        row: &OutboundRow,
        claimed_at: DateTime<Utc>,
        provider: Option<&str>,
        handle: &str,
        transport: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let mut receipt_id: Option<String> = None;
        let (status, delivery_status, delivery_transport, delivery_error, delivered_at) =
            if let (Some(provider), true) = (provider, !handle.is_empty()) {
                lock_delivery_handle(&mut tx, provider, handle).await?;
                let receipt = sqlx::query(
                    r#"SELECT "id", "status", "transport", "errorCode", "occurredAt"
                       FROM "messaging_delivery_receipts"
                       WHERE "provider" = $1 AND "handle" = $2"#,
                )
                .bind(provider)
                .bind(handle)
                .fetch_optional(&mut *tx)
                .await?;
                match receipt {
                    Some(r) => {
                        receipt_id = Some(column(&r, "id")?);
                        let receipt_status: String = column(&r, "status")?;
                        let occurred_at = utc_timestamp(&r, "occurredAt")?;
                        let transport_value: Option<String> = column(&r, "transport")?;
                        let error_code: Option<String> = column(&r, "errorCode")?;
                        let normalized = normalize_delivery_status(&receipt_status);
                        let merged = normalized
                            .map(|n| merge_delivery_status(Some("accepted"), n))
                            .unwrap_or("accepted");
                        let delivered_at: Option<DateTime<Utc>> =
                            if merged == "delivered" || merged == "read" {
                                Some(occurred_at)
                            } else {
                                None
                            };
                        let merged_transport = transport_value.or_else(|| transport.map(str::to_owned));
                        let merged_error: Option<String> = if merged == "failed" {
                            error_code
                        } else {
                            None
                        };
                        (
                            outbox_status_for_delivery(merged),
                            merged.to_owned(),
                            merged_transport,
                            merged_error,
                            delivered_at,
                        )
                    }
                    None => (
                        "sent",
                        "accepted".to_owned(),
                        transport.map(str::to_owned),
                        None,
                        None,
                    ),
                }
            } else {
                ("sent", "accepted".to_owned(), transport.map(str::to_owned), None, None)
            };
        let settled = sqlx::query(
            r#"UPDATE "messaging_outbound"
               SET "provider" = $2, "providerHandle" = $3, "status" = $4,
                   "deliveryStatus" = $5, "deliveryTransport" = $6,
                   "deliveryErrorCode" = $7, "deliveredAt" = $8, "claimedAt" = NULL,
                   "updatedAt" = now()
               WHERE "id" = $1 AND "status" = 'sent' AND "providerHandle" IS NULL
                 AND "updatedAt" = $9"#,
        )
        .bind(&row.id)
        .bind(provider)
        .bind(handle)
        .bind(status)
        .bind(&delivery_status)
        .bind(&delivery_transport)
        .bind(&delivery_error)
        .bind(delivered_at)
        .bind(claimed_at)
        .execute(&mut *tx)
        .await?;
        if settled.rows_affected() != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        if let Some(receipt_id) = receipt_id {
            sqlx::query(r#"DELETE FROM "messaging_delivery_receipts" WHERE "id" = $1"#)
                .bind(&receipt_id)
                .execute(&mut *tx)
                .await?;
        }
        cancel_send_job(&mut *tx, &row.id).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Settles a row that will never go out and removes its backup job.
    pub async fn finish_failed(
        &self,
        row: &OutboundRow,
        claimed_at: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let settled = sqlx::query(
            r#"UPDATE "messaging_outbound"
               SET "status" = 'failed', "claimedAt" = NULL, "updatedAt" = now()
               WHERE "id" = $1 AND "status" = 'sent' AND "providerHandle" IS NULL
                 AND "updatedAt" = $2"#,
        )
        .bind(&row.id)
        .bind(claimed_at)
        .execute(&mut *tx)
        .await?;
        if settled.rows_affected() != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        cancel_send_job(&mut *tx, &row.id).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Releases a claimed row back to `retry` after a clean transient
    /// failure (the backup job carries on from there).
    pub async fn release_retry(
        &self,
        row: &OutboundRow,
        claimed_at: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let n = sqlx::query(
            r#"UPDATE "messaging_outbound"
               SET "status" = 'retry', "claimedAt" = NULL, "updatedAt" = now()
               WHERE "id" = $1 AND "status" = 'sent' AND "providerHandle" IS NULL
                 AND "updatedAt" = $2"#,
        )
        .bind(&row.id)
        .bind(claimed_at)
        .execute(&self.pool)
        .await?;
        Ok(n.rows_affected() == 1)
    }

    /// Releases a held row back to `pending` (paused space, vendor cap).
    pub async fn release_held(
        &self,
        row: &OutboundRow,
        claimed_at: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let n = sqlx::query(
            r#"UPDATE "messaging_outbound"
               SET "status" = 'pending', "claimedAt" = NULL, "updatedAt" = now()
               WHERE "id" = $1 AND "status" = 'sent' AND "providerHandle" IS NULL
                 AND "updatedAt" = $2"#,
        )
        .bind(&row.id)
        .bind(claimed_at)
        .execute(&self.pool)
        .await?;
        Ok(n.rows_affected() == 1)
    }

    /// Fails a waiting row with no lane (TS `sendJob` no-lane branch).
    pub async fn fail_waiting(&self, id: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"UPDATE "messaging_outbound"
               SET "status" = 'failed', "updatedAt" = now()
               WHERE "id" = $1 AND "status" IN ('pending', 'retry')"#,
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Increments the identity's outbound-since-inbound counter. Never
    /// fails the send (TS `countOutbound`): the caller logs and moves on.
    pub async fn count_outbound(&self, identity_id: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"UPDATE "messaging_identities"
               SET "outboundSinceInbound" = "outboundSinceInbound" + 1, "updatedAt" = now()
               WHERE "id" = $1"#,
        )
        .bind(identity_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Enqueues (or moves up) the backup job for a row, in the caller's
    /// transaction when given one. Outside a transaction this is its own
    /// statement; the replace key coalesces with any queued backup job.
    pub async fn enqueue_backup(&self, outbound_id: &str, at: DateTime<Utc>) -> Result<(), sqlx::Error> {
        enqueue_send_job(&self.pool, outbound_id, at).await
    }

    /// Cancels the backup job row (by replace key) outside a transaction.
    pub async fn cancel_backup(&self, outbound_id: &str) -> Result<(), sqlx::Error> {
        cancel_send_job(&self.pool, outbound_id).await
    }
}

fn next_slot(at: DateTime<Utc>, ms: i64) -> Result<DateTime<Utc>, sqlx::Error> {
    at.checked_add_signed(chrono::Duration::milliseconds(ms))
        .ok_or_else(|| sqlx::Error::Protocol("outbound timestamp is out of range".to_owned()))
}

async fn enqueue_send_job(
    conn: impl sqlx::Executor<'_, Database = sqlx::Postgres>,
    outbound_id: &str,
    at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(ENQUEUE_JOB_SQL)
        .bind("messaging.send")
        .bind(json!({ "outboundId": outbound_id }))
        .bind(Option::<String>::None)
        .bind(at)
        .bind(SEND_MAX_ATTEMPTS)
        .bind(send_job_key(outbound_id))
        .execute(conn)
        .await?;
    Ok(())
}

async fn cancel_send_job(
    conn: impl sqlx::Executor<'_, Database = sqlx::Postgres>,
    outbound_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM public.rakazo_jobs WHERE \"key\" = $1")
        .bind(send_job_key(outbound_id))
        .execute(conn)
        .await?;
    Ok(())
}

/// TS `lockLane`: the identity/channel row first, then the advisory lock,
/// always in that order.
async fn lock_lane(
    conn: &mut sqlx::PgConnection,
    lane: &Lane,
) -> Result<(), sqlx::Error> {
    match lane {
        Lane::Dm(id) => {
            sqlx::query(r#"SELECT "id" FROM "messaging_identities" WHERE "id" = $1 FOR UPDATE"#)
                .bind(id)
                .execute(&mut *conn)
                .await?;
        }
        Lane::Thread(thread_id) => {
            sqlx::query(r#"SELECT "id" FROM "messaging_channels" WHERE "threadId" = $1 FOR UPDATE"#)
                .bind(thread_id)
                .execute(&mut *conn)
                .await?;
        }
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("messaging_outbound:{}", lane.key()))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// TS `lockDeliveryHandle`.
async fn lock_delivery_handle(
    conn: &mut sqlx::PgConnection,
    provider: &str,
    handle: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("messaging_delivery:{provider}:{handle}"))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// TS `normalizeDeliveryStatus`: provider token onto the delivery
/// lifecycle; unknown tokens are null (ignored).
pub fn normalize_delivery_status(status: &str) -> Option<&'static str> {
    match status.trim().to_uppercase().as_str() {
        "ERROR" | "DECLINED" | "FAILED" => Some("failed"),
        "SENT" => Some("sent"),
        "DELIVERED" => Some("delivered"),
        "READ" => Some("read"),
        _ => None,
    }
}

fn progress_rank(state: &str) -> i32 {
    match state {
        "accepted" => 1,
        "sent" => 2,
        "delivered" => 3,
        "read" => 4,
        _ => 0,
    }
}

/// TS `mergeDeliveryStatus`: monotonic so out-of-order callbacks never
/// downgrade; `failed` is terminal over accepted/sent but never
/// overwrites delivered/read.
pub fn merge_delivery_status(current: Option<&str>, incoming: &str) -> &'static str {
    let Some(current) = current else { return static_state(incoming) };
    if !matches!(current, "accepted" | "sent" | "delivered" | "read" | "failed") {
        return static_state(incoming);
    }
    if current == incoming {
        return static_state(current);
    }
    if current == "failed" {
        return "failed";
    }
    if incoming == "failed" {
        return if current == "delivered" || current == "read" {
            static_state(current)
        } else {
            "failed"
        };
    }
    if progress_rank(incoming) >= progress_rank(current) {
        static_state(incoming)
    } else {
        static_state(current)
    }
}

fn static_state(state: &str) -> &'static str {
    match state {
        "accepted" => "accepted",
        "sent" => "sent",
        "delivered" => "delivered",
        "read" => "read",
        _ => "failed",
    }
}

pub fn outbox_status_for_delivery(state: &str) -> &'static str {
    if state == "failed" { "failed" } else { "sent" }
}

/// The lane's space for pause checks: the identity's space for DMs, the
/// thread's space for thread lanes (TS `lanePaused`).
pub async fn lane_space_id(pool: &PgPool, lane: &Lane) -> Result<Option<String>, sqlx::Error> {
    match lane {
        Lane::Dm(id) => {
            let space: Option<String> =
                sqlx::query_scalar(r#"SELECT "spaceId" FROM "messaging_identities" WHERE "id" = $1"#)
                    .bind(id)
                    .fetch_optional(pool)
                    .await?;
            Ok(space)
        }
        Lane::Thread(thread_id) => {
            let space: Option<String> =
                sqlx::query_scalar(r#"SELECT "spaceId" FROM "threads" WHERE "id" = $1"#)
                    .bind(thread_id)
                    .fetch_optional(pool)
                    .await?;
            Ok(space)
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_status_merge_is_monotonic() {
        assert_eq!(merge_delivery_status(None, "sent"), "sent");
        assert_eq!(merge_delivery_status(Some("accepted"), "delivered"), "delivered");
        assert_eq!(merge_delivery_status(Some("delivered"), "sent"), "delivered");
        assert_eq!(merge_delivery_status(Some("sent"), "failed"), "failed");
        assert_eq!(merge_delivery_status(Some("read"), "failed"), "read");
        assert_eq!(merge_delivery_status(Some("failed"), "delivered"), "failed");
        assert_eq!(merge_delivery_status(Some("bogus"), "sent"), "sent");
        assert_eq!(normalize_delivery_status(" delivered "), Some("delivered"));
        assert_eq!(normalize_delivery_status("ERROR"), Some("failed"));
        assert_eq!(normalize_delivery_status("queued"), None);
        assert_eq!(outbox_status_for_delivery("failed"), "failed");
        assert_eq!(outbox_status_for_delivery("accepted"), "sent");
    }

    #[test]
    fn lane_of_prefers_identity() {
        let row = OutboundRow {
            id: "o1".into(),
            idempotency_key: "k".into(),
            kind: "dm".into(),
            identity_id: Some("id1".into()),
            thread_id: Some("t1".into()),
            body: "hi".into(),
            status: "pending".into(),
            provider_handle: None,
            source_message_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        assert_eq!(Lane::of(&row), Some(Lane::Dm("id1".into())));
        assert_eq!(send_job_key("o1"), "messaging.send:o1");
    }
}
