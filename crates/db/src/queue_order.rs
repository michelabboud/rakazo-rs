//! MSG-11: named-queue order for the lease queue (TS
//! `packages/adapters/src/runs/wakeups/named-queue-order.ts`
//! over `rakazo_jobs`): what is queued ahead of a keyed
//! job, the transaction-scoped order lock the claimer
//! also takes, and releasing the followers at a queue's
//! head. Also the settle job's clock and sealing helpers
//! (TS `messaging/intake/settle-inbound.ts`): arrival and
//! stop times compare in database time only, and the
//! sealed text's location names stay `graphile_worker.jobs`
//! / `payload.text` so both versions open it (F2).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Row, Transaction};

use rakazo_auth::content_crypto::{
    ContentDecryptionError, ContentLocation, ciphertext_key_id, decrypt_text, encrypt_text,
};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::inbound_files::settle_job_key;

use crate::error::Result;
use crate::pg_timestamp::optional_utc_timestamp;
use crate::queue::LOCK_QUEUE_SQL;

/// Transaction-scoped advisory lock for a named queue's
/// ordering writes (TS `LOCK_QUEUE_SQL`): the same lock
/// the claimer takes, so settlement and hand-off
/// serialize against claims.
pub async fn lock_queue_in(tx: &mut Transaction<'_, Postgres>, queue_name: &str) -> Result<()> {
    sqlx::query(LOCK_QUEUE_SQL)
        .bind(queue_name)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

const UNFINISHED_IN_QUEUE: &str = "\
  FROM public.rakazo_jobs AS jobs \
  WHERE jobs.queue_name = $1::text AND jobs.key IS DISTINCT FROM $2::text \
    AND (jobs.attempts < jobs.max_attempts OR jobs.locked_at IS NOT NULL)";

/// When the last unfinished job of `queue` queued ahead
/// of the one keyed `key` is due: all of them while that
/// one is not queued. A job keeps its id when replaced,
/// so its place is when it was first recorded. The bool
/// says whether the keyed job is recorded at all, read in
/// the same query (TS `PENDING_UNTIL_SQL`).
pub async fn pending_until(
    pool: &PgPool,
    queue_name: &str,
    key: &str,
) -> Result<(Option<DateTime<Utc>>, bool)> {
    let sql = format!(
        "WITH own AS (SELECT id FROM public.rakazo_jobs WHERE key = $2::text) \
         SELECT \
           (SELECT max(jobs.run_at) {UNFINISHED_IN_QUEUE} \
             AND jobs.id < coalesce((SELECT id FROM own), 9223372036854775807)) AS run_at, \
           EXISTS (SELECT 1 FROM own) AS own"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(queue_name)
        .bind(key)
        .fetch_one(pool)
        .await?;
    Ok((optional_utc_timestamp(&row, "run_at")?, row.try_get("own")?))
}

/// Makes the followers at the head of `queue` due now, a
/// millisecond apart, up to the first job that is not one
/// or is running; the job keyed `except_key` is left out
/// (TS `RELEASE_FOLLOWERS_SQL`). The follower mark is
/// read from the stored payload, with or without its
/// correlation wrapper, and a job without it is no
/// follower.
pub async fn release_followers_in(
    tx: &mut Transaction<'_, Postgres>,
    queue_name: &str,
    except_key: Option<&str>,
) -> Result<()> {
    let sql = format!(
        "WITH queued AS (\
           SELECT jobs.id, jobs.run_at, jobs.locked_at IS NULL AND coalesce(\
               coalesce(jobs.payload->'payload'->>'follower', jobs.payload->>'follower') = 'true',\
               false\
             ) AS follower \
           {UNFINISHED_IN_QUEUE}\
         ), head AS (\
           SELECT id, run_at, row_number() OVER (ORDER BY run_at, id) - 1 AS place \
           FROM queued \
           WHERE follower \
             AND run_at < coalesce(\
               (SELECT min(run_at) FROM queued WHERE NOT follower), 'infinity'::timestamptz)\
         ) \
         UPDATE public.rakazo_jobs AS jobs \
         SET run_at = least(head.run_at, now() + head.place * interval '1 millisecond') \
         FROM head \
         WHERE jobs.id = head.id"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(queue_name)
        .bind(except_key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// When a direct message arrived, by the database's
/// clock in epoch ms: the clock a stop's row is stamped
/// with, so the two compare correctly however far an
/// instance's own clock has drifted (TS
/// `inboundArrivalTime`).
pub async fn inbound_arrival_time_ms(pool: &PgPool) -> Result<i64> {
    let row = sqlx::query(r#"SELECT clock_timestamp() AS "now""#)
        .fetch_one(pool)
        .await?;
    let now = crate::pg_timestamp::utc_timestamp(&row, "now")?;
    Ok(now.timestamp_millis())
}

/// Whether the owner sent "stop" on this line at or after
/// `since_ms` (database time): a message that arrived
/// before it still joins the chat when it settles, but
/// starts no turn (TS `stoppedSince`). The stop reply's
/// key prefix is `command:stop:<identity>:`.
pub async fn stopped_since(pool: &PgPool, identity_id: &str, since_ms: i64) -> Result<bool> {
    let since = DateTime::from_timestamp_millis(since_ms).unwrap_or(DateTime::UNIX_EPOCH);
    let prefix = format!("command:stop:{identity_id}:");
    let found: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM messaging_outbound
           WHERE "identityId" = $1 AND "createdAt" >= $2
             AND left("idempotencyKey", char_length($3)) = $3)"#,
    )
    .bind(identity_id)
    .bind(since)
    .bind(&prefix)
    .fetch_one(pool)
    .await?;
    Ok(found)
}

/// The settle job's text location, bound to its job and
/// sender so a copy anywhere else fails to open (F2).
pub fn settle_text_location(provider: &str, handle: &str, identity_id: &str) -> ContentLocation {
    ContentLocation {
        table: "graphile_worker.jobs".to_owned(),
        column: "payload.text".to_owned(),
        row_id: settle_job_key(provider, handle),
        owner: identity_id.to_owned(),
    }
}

/// What the person wrote, for their message's settle job:
/// sealed under their Space's current key, since the job
/// queue's table sits outside content encryption. It
/// stays plaintext only where content encryption is off
/// (no key ring; TS `sealSettleText`).
pub fn seal_settle_text(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    provider: &str,
    handle: &str,
    identity_id: &str,
    text: &str,
) -> Result<String> {
    let Some(ring) = ring else {
        return Ok(text.to_owned());
    };
    let key = ring
        .current_for_space(space_id)
        .ok_or_else(|| sqlx::Error::RowNotFound)?;
    Ok(encrypt_text(
        &key,
        &settle_text_location(provider, handle, identity_id),
        text,
    ))
}

/// The settle job's text as the person wrote it; only a
/// key of their Space opens it (TS `openSettleText`).
pub fn open_settle_text(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    provider: &str,
    handle: &str,
    identity_id: &str,
    sealed: &str,
) -> std::result::Result<String, ContentDecryptionError> {
    if ciphertext_key_id(sealed).is_none() {
        return Ok(sealed.to_owned());
    }
    let ring = ring.ok_or_else(|| {
        ContentDecryptionError("Inbound message encryption is unavailable".into())
    })?;
    let key_id = ciphertext_key_id(sealed).expect("checked above");
    let key = ring
        .key_by_id(key_id)
        .ok_or_else(|| ContentDecryptionError("Inbound message key is unavailable".into()))?;
    if key.space_id != space_id {
        return Err(ContentDecryptionError(
            "Inbound message names another Space's key".into(),
        ));
    }
    decrypt_text(
        &key,
        &settle_text_location(provider, handle, identity_id),
        sealed,
    )
}
