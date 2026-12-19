//! MSG-4 additions to `MessagingOutboundRepository`: settlement
//! (sent/failed with the Q6 file notice, releases), the direct
//! thread and artifact stores (Q4/Q5), the invite gate (Q7), the
//! stalled-rows sweep query and lane wake (Q17/step 7), plus the
//! outage classifier and backoff the settlement retry uses
//! (Q11/Q13). Split out of `messaging_outbound.rs` for the
//! file-size ratchet; the claim/record core stays there.

use chrono::{DateTime, Utc};
use sqlx::Postgres;

use crate::messaging_outbound::{
    Lane, MessagingOutboundRepository, OutboundRow, SEND_BACKUP_MS, cancel_send_job,
    enqueue_send_job, lock_delivery_handle, merge_delivery_status, normalize_delivery_status,
    outbox_status_for_delivery, send_job_key,
};
use crate::pg_row::column;
use crate::pg_timestamp::{optional_utc_timestamp, utc_timestamp};

/// How long before a claim goes stale the sender stops waiting for a
/// call it cannot abort (TS `STALE_MARGIN_MS`).
pub const SEND_STALE_MARGIN_MS: i64 = 10_000;
/// A message still unsent this long after its last change has lost
/// its backup job (TS `STALLED_OUTBOUND_MS`).
pub const STALLED_OUTBOUND_MS: i64 = 5 * 60_000;
/// Rows per sweep page (TS `SWEEP_BATCH`).
pub const SWEEP_BATCH: i64 = 100;

impl MessagingOutboundRepository {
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
        let mut tx = self.pool().begin().await?;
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
                        let merged_transport =
                            transport_value.or_else(|| transport.map(str::to_owned));
                        let merged_error: Option<String> =
                            if merged == "failed" { error_code } else { None };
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
                (
                    "sent",
                    "accepted".to_owned(),
                    transport.map(str::to_owned),
                    None,
                    None,
                )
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
        self.finish_failed_with_notice(row, claimed_at, None).await
    }

    /// Like `finish_failed`, plus the file notice (Q6): when a file
    /// row's send failed at the provider, record one more row saying
    /// so, keyed `<key>:notice`, in the file's own place (its
    /// `createdAt`), with its own backup job, in this transaction.
    pub async fn finish_failed_with_notice(
        &self,
        row: &OutboundRow,
        claimed_at: DateTime<Utc>,
        attachment_name: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool().begin().await?;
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
        if let Some(name) = attachment_name {
            let now = Utc::now();
            let inserted: Option<String> = sqlx::query_scalar(
                r#"INSERT INTO "messaging_outbound"
                     ("id", "idempotencyKey", "kind", "identityId", "threadId", "body",
                      "status", "sourceMessageId", "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7, $8, $9)
                   ON CONFLICT ("idempotencyKey") DO NOTHING RETURNING "id""#,
            )
            .bind(crate::chat_blocks::new_id("out"))
            .bind(format!("{}:notice", row.idempotency_key))
            .bind(&row.kind)
            .bind(&row.identity_id)
            .bind(&row.thread_id)
            .bind(format!("Could not send \"{name}\"."))
            .bind(&row.source_message_id)
            .bind(row.created_at)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(id) = inserted {
                let backup_at = now + chrono::Duration::milliseconds(SEND_BACKUP_MS);
                enqueue_send_job(&mut *tx, &id, backup_at).await?;
            }
        }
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
        .execute(self.pool())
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
        .execute(self.pool())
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
        .execute(self.pool())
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
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Enqueues (or moves up) the backup job for a row, in the caller's
    /// transaction when given one. Outside a transaction this is its own
    /// statement; the replace key coalesces with any queued backup job.
    pub async fn enqueue_backup(
        &self,
        outbound_id: &str,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        enqueue_send_job(self.pool(), outbound_id, at).await
    }

    /// Cancels the backup job row (by replace key) outside a transaction.
    pub async fn cancel_backup(&self, outbound_id: &str) -> Result<(), sqlx::Error> {
        cancel_send_job(self.pool(), outbound_id).await
    }

    /// Caches the conversation id learned by opening a direct thread
    /// (Q4, TS `resolveDirectThread`).
    pub async fn set_dm_thread_id(
        &self,
        identity_id: &str,
        thread_id: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"UPDATE "messaging_identities" SET "dmThreadId" = $2, "updatedAt" = now()
               WHERE "id" = $1"#,
        )
        .bind(identity_id)
        .bind(thread_id)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The artifact a reply's file row sends, scoped to the
    /// identity's space (Q5). Another space's artifact reads as
    /// missing, never as another space's file.
    pub async fn load_artifact(
        &self,
        artifact_id: &str,
        space_id: &str,
    ) -> Result<Option<ArtifactRef>, sqlx::Error> {
        let row = sqlx::query(
            r#"SELECT "name", "mimeType", "storageKey", "userId" FROM "artifacts"
               WHERE "id" = $1 AND "spaceId" = $2"#,
        )
        .bind(artifact_id)
        .bind(space_id)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref()
            .map(|r| {
                Ok(ArtifactRef {
                    name: column(r, "name")?,
                    mime_type: column(r, "mimeType")?,
                    storage_key: column(r, "storageKey")?,
                    user_id: column(r, "userId")?,
                })
            })
            .transpose()
    }

    /// One sweep page of stalled rows (Q17): waiting rows, or this
    /// release's claims, unchanged since `before`, past the cursor
    /// `(at, id)` when given, oldest first.
    pub async fn stalled(
        &self,
        before: DateTime<Utc>,
        cursor: Option<(DateTime<Utc>, &str)>,
    ) -> Result<Vec<(String, DateTime<Utc>)>, sqlx::Error> {
        let (cursor_at, cursor_id) = match cursor {
            Some((at, id)) => (Some(at), Some(id.to_owned())),
            None => (None, None),
        };
        let rows = sqlx::query(
            r#"SELECT "id", "updatedAt" FROM "messaging_outbound"
               WHERE (("status" IN ('pending', 'retry'))
                      OR ("status" = 'sent' AND "providerHandle" IS NULL
                          AND "claimedAt" IS NOT NULL))
                 AND "updatedAt" < $1
                 AND ($2::timestamptz IS NULL OR "updatedAt" > $2
                      OR ("updatedAt" = $2 AND "id" > $3))
               ORDER BY "updatedAt" ASC, "id" ASC LIMIT $4"#,
        )
        .bind(before)
        .bind(cursor_at)
        .bind(cursor_id)
        .bind(SWEEP_BATCH)
        .fetch_all(self.pool())
        .await?;
        let mut page = Vec::with_capacity(rows.len());
        for row in &rows {
            page.push((column(row, "id")?, utc_timestamp(row, "updatedAt")?));
        }
        Ok(page)
    }

    /// Moves the backup job of the lane's first waiting row to now,
    /// in the caller's transaction, so a message recorded by this
    /// process (the API) does not wait out its backup delay
    /// (MSG-4 step 7; TS sends from the recording process itself,
    /// here the worker sends). True when a job moved.
    pub async fn wake_lane(
        &self,
        tx: &mut sqlx::Transaction<'_, Postgres>,
        lane: &Lane,
    ) -> Result<bool, sqlx::Error> {
        let (where_sql, lane_value) = lane.where_sql();
        let head_sql = format!(
            r#"SELECT "id" FROM "messaging_outbound"
               WHERE {where_sql} AND "status" IN ('pending', 'retry')
               ORDER BY "createdAt" ASC, "id" ASC LIMIT 1"#
        );
        let head: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(head_sql.as_str()))
            .bind(&lane_value)
            .fetch_optional(&mut **tx)
            .await?;
        let Some(head_id) = head else {
            return Ok(false);
        };
        let moved = sqlx::query(
            r#"UPDATE public.rakazo_jobs SET "run_at" = now(), "updated_at" = now()
               WHERE "key" = $1 AND "locked_at" IS NULL"#,
        )
        .bind(send_job_key(&head_id))
        .execute(&mut **tx)
        .await?;
        Ok(moved.rows_affected() == 1)
    }

    /// The invite gate (Q7), evaluated inside the caller's
    /// transaction in TS order: cross-space communication (bots
    /// locked `FOR NO KEY UPDATE` by id), the connection row locked
    /// `FOR UPDATE` and still pending, the requester bot's person
    /// not deactivated, and the outbound row still present. The
    /// caller sends inside this same transaction, so a revoke
    /// either wins before the gate or waits behind the lock.
    pub async fn connect_invite_gate(
        &self,
        tx: &mut sqlx::Transaction<'_, Postgres>,
        outbound_id: &str,
        requester_bot_id: &str,
        target_bot_id: &str,
    ) -> Result<InviteGate, sqlx::Error> {
        let bots = sqlx::query(
            r#"SELECT "id", "spaceId", "crossSpaceCommunication", "archivedAt" FROM "bots"
               WHERE "id" = $1 OR "id" = $2 ORDER BY "id" FOR NO KEY UPDATE"#,
        )
        .bind(requester_bot_id)
        .bind(target_bot_id)
        .fetch_all(&mut **tx)
        .await?;
        if bots.len() != 2 {
            return Ok(InviteGate::Refuse);
        }
        let mut spaces = Vec::with_capacity(2);
        let mut cross = true;
        for bot in &bots {
            let archived = optional_utc_timestamp(bot, "archivedAt")?;
            if archived.is_some() {
                return Ok(InviteGate::Refuse);
            }
            spaces.push(column::<String>(bot, "spaceId")?);
            cross = cross && column::<bool>(bot, "crossSpaceCommunication")?;
        }
        if spaces[0] != spaces[1] && !cross {
            return Ok(InviteGate::Refuse);
        }
        let connection: Option<String> = sqlx::query_scalar(
            r#"SELECT "status" FROM "agent_connections"
               WHERE "requesterBotId" = $1 AND "targetBotId" = $2 FOR UPDATE"#,
        )
        .bind(requester_bot_id)
        .bind(target_bot_id)
        .fetch_optional(&mut **tx)
        .await?;
        if connection.as_deref() != Some("pending") {
            return Ok(InviteGate::Refuse);
        }
        let requester_user: Option<String> =
            sqlx::query_scalar(r#"SELECT "userId" FROM "bots" WHERE "id" = $1"#)
                .bind(requester_bot_id)
                .fetch_optional(&mut **tx)
                .await?;
        if let Some(user_id) = requester_user {
            let deactivated: bool = sqlx::query_scalar(
                r#"SELECT EXISTS (SELECT 1 FROM "user" WHERE "id" = $1 AND "deactivatedAt" IS NOT NULL)"#,
            )
            .bind(&user_id)
            .fetch_one(&mut **tx)
            .await?;
            if deactivated {
                return Ok(InviteGate::Refuse);
            }
        }
        let present: Option<String> =
            sqlx::query_scalar(r#"SELECT "id" FROM "messaging_outbound" WHERE "id" = $1"#)
                .bind(outbound_id)
                .fetch_optional(&mut **tx)
                .await?;
        if present.is_none() {
            return Ok(InviteGate::Refuse);
        }
        Ok(InviteGate::Send)
    }
}

/// The artifact a file row sends (Q5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRef {
    pub name: String,
    pub mime_type: String,
    pub storage_key: String,
    pub user_id: String,
}

/// The invite gate's answer (Q7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteGate {
    Send,
    Refuse,
}

/// Bounded backoff for reconnecting to a database that is out of
/// connections or unavailable (TS `databaseCapacityBackoffMs`).
pub fn database_capacity_backoff_ms(attempt: u32) -> i64 {
    std::cmp::min(30_000, 200 * 2_i64.pow(attempt.min(8)))
}

/// Whether an error means the database is unavailable rather than
/// that the work is wrong (TS `isDatabaseUnavailable`, PostgreSQL
/// codes; the same list the API startup classifier uses).
pub fn database_unavailable(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Io(_)
            | sqlx::Error::Tls(_)
            | sqlx::Error::PoolTimedOut
            | sqlx::Error::PoolClosed
    ) || error
        .as_database_error()
        .and_then(|e| e.code())
        .is_some_and(|code| {
            matches!(
                code.as_ref(),
                "25006"
                    | "53300"
                    | "57P01"
                    | "57P02"
                    | "57P03"
                    | "08000"
                    | "08001"
                    | "08003"
                    | "08004"
                    | "08006"
            )
        })
}
