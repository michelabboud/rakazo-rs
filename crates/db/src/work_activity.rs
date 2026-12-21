//! Live status cards (MSG-23): the token tables, the work
//! state a card shows, and the statement-level pieces of TS
//! `work-activity.ts`. Row security gives both tables only a
//! system policy, so every statement runs in a system
//! transaction with the TS reason. The follower that watches
//! run changes and pushes to Apple lives in the worker; the
//! APNs trait and bodies live in `rakazo_adapters`.
//!
//! Recorded cuts: an over-cap card is deleted here and its
//! end push is not sent (no APNs client exists until MTG-15;
//! TS sends the end before deleting). Event payloads that do
//! not open are skipped where TS's decrypted read would throw
//! into a logged sync failure.

use std::collections::HashSet;

use chrono::{DateTime, NaiveDateTime, Utc};
use hmac::{Hmac, Mac};
use rakazo_auth::secret_seal::{open_secret, seal_secret};
use rakazo_contracts::work_activity::WorkActivityState;
use sha2::Sha256;
use sqlx::{PgPool, Row};

use crate::error::{DbError, Result};
use crate::push_registrations::token_digest;
use crate::system_tx::{self, Isolation};

/// The state computation half (snapshot, step lines, cache).
pub use crate::work_activity_state::{
    StepCache, WORK_ACTIVITY_ROWS, WorkSnapshot, concerned_users, work_count, work_snapshot,
};

/// TS `MAX_CARDS_PER_USER`.
pub const MAX_CARDS_PER_USER: i64 = 5;

/// The sealed card token's record id (TS `recordId`).
pub fn card_record_id(token_digest: &str) -> String {
    format!("work-activity:{token_digest}")
}

/// The sealed start token's record id (TS `startRecordId`).
pub fn start_record_id(token_digest: &str) -> String {
    format!("work-activity-start:{token_digest}")
}

/// HMAC-SHA-256 (hex) of the state JSON under the encryption
/// key (TS `sync`'s digest): keyed, so the stored digest
/// reveals nothing about the chat content it stands for.
pub fn state_digest(state: &WorkActivityState, key: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("hmac accepts any key");
    mac.update(state.to_json_text().as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// One registered card row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardRow {
    pub token_digest: String,
    pub user_id: String,
    pub session_id: String,
    pub ciphertext: String,
    pub last_state: Option<String>,
    pub last_waiting: i32,
}

/// One phone registered to have cards started for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartRow {
    pub token_digest: String,
    pub user_id: String,
    pub session_id: String,
    pub ciphertext: String,
    pub started_at: Option<DateTime<Utc>>,
}

fn naive(value: DateTime<Utc>) -> NaiveDateTime {
    value.naive_utc()
}

fn utc(value: NaiveDateTime) -> DateTime<Utc> {
    value.and_utc()
}

fn card_of(row: &sqlx::postgres::PgRow) -> Result<CardRow> {
    Ok(CardRow {
        token_digest: row.try_get("tokenDigest")?,
        user_id: row.try_get("userId")?,
        session_id: row.try_get("sessionId")?,
        ciphertext: row.try_get("ciphertext")?,
        last_state: row.try_get("lastState")?,
        last_waiting: row.try_get("lastWaiting")?,
    })
}

/// Register a card token (TS `register` minus the end pushes
/// and the follow-up sync): nothing at work answers `None`;
/// an own row refreshes session and `createdAt` keeping
/// `lastState`; another account's row of this digest is
/// dropped. Returns the over-cap cards that were deleted
/// (oldest beyond five), oldest first by `createdAt` desc
/// order — the caller would end them on their phones.
pub async fn register_card(
    pool: &PgPool,
    encryption_key: &str,
    user_id: &str,
    session_id: &str,
    token: &str,
    now: DateTime<Utc>,
) -> Result<Option<Vec<CardRow>>> {
    if work_count(pool, user_id).await? == 0 {
        return Ok(None);
    }
    let digest = token_digest(token);
    let mut tx = system_tx::begin(
        pool,
        "drop a live status card another account registered",
        Isolation::ReadCommitted,
    )
    .await?;
    sqlx::query(
        r#"DELETE FROM work_activity_tokens
           WHERE "tokenDigest" = $1 AND "userId" <> $2"#,
    )
    .bind(&digest)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    let refreshed = sqlx::query(
        r#"UPDATE work_activity_tokens SET "sessionId" = $1, "createdAt" = $2
           WHERE "tokenDigest" = $3 AND "userId" = $4"#,
    )
    .bind(session_id)
    .bind(naive(now))
    .bind(&digest)
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if refreshed == 0 {
        let sealed = seal_secret(encryption_key, &card_record_id(&digest), token);
        sqlx::query(
            r#"INSERT INTO work_activity_tokens
                 ("tokenDigest", "userId", "sessionId", ciphertext, "createdAt")
               VALUES ($1,$2,$3,$4,$5)
               ON CONFLICT ("tokenDigest") DO UPDATE
                 SET "userId" = EXCLUDED."userId",
                     "sessionId" = EXCLUDED."sessionId",
                     "createdAt" = EXCLUDED."createdAt""#,
        )
        .bind(&digest)
        .bind(user_id)
        .bind(session_id)
        .bind(&sealed)
        .bind(naive(now))
        .execute(&mut *tx)
        .await?;
    }
    // This phone shows the work now: it is started no other
    // card for it, even once this one goes.
    sqlx::query(
        r#"UPDATE work_activity_start_tokens SET "startedAt" = $1
           WHERE "userId" = $2 AND "sessionId" = $3"#,
    )
    .bind(naive(now))
    .bind(user_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    let extras = sqlx::query(
        r#"SELECT "tokenDigest", "userId", "sessionId", ciphertext,
                  "lastState", "lastWaiting"
           FROM work_activity_tokens
           WHERE "userId" = $1 ORDER BY "createdAt" DESC
           OFFSET $2"#,
    )
    .bind(user_id)
    .bind(MAX_CARDS_PER_USER)
    .fetch_all(&mut *tx)
    .await?;
    let evicted: Vec<CardRow> = extras.iter().map(card_of).collect::<Result<Vec<_>>>()?;
    for card in &evicted {
        sqlx::query(
            r#"DELETE FROM work_activity_tokens
               WHERE "tokenDigest" = $1 AND "userId" = $2"#,
        )
        .bind(&card.token_digest)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Some(evicted))
}

/// Register a phone for card starts (TS `registerStarts`):
/// another account's row of this digest is dropped; an own
/// row refreshes session and `createdAt`; a new digest
/// replaces this session's earlier phones keeping the newest
/// `startedAt` among them, so a card the person closed does
/// not come back for the same work. Over five phones, the
/// oldest are dropped.
pub async fn register_start(
    pool: &PgPool,
    encryption_key: &str,
    user_id: &str,
    session_id: &str,
    token: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let digest = token_digest(token);
    let mut tx = system_tx::begin(
        pool,
        "drop a phone another account registered for live status cards",
        Isolation::ReadCommitted,
    )
    .await?;
    sqlx::query(
        r#"DELETE FROM work_activity_start_tokens
           WHERE "tokenDigest" = $1 AND "userId" <> $2"#,
    )
    .bind(&digest)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    let refreshed = sqlx::query(
        r#"UPDATE work_activity_start_tokens SET "sessionId" = $1, "createdAt" = $2
           WHERE "tokenDigest" = $3 AND "userId" = $4"#,
    )
    .bind(session_id)
    .bind(naive(now))
    .bind(&digest)
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if refreshed == 0 {
        let previous = sqlx::query(
            r#"SELECT "tokenDigest" AS token_digest, "startedAt" AS started_at
               FROM work_activity_start_tokens
               WHERE "userId" = $1 AND "sessionId" = $2"#,
        )
        .bind(user_id)
        .bind(session_id)
        .fetch_all(&mut *tx)
        .await?;
        let mut carried: Option<NaiveDateTime> = None;
        let mut previous_digests: Vec<String> = Vec::with_capacity(previous.len());
        for row in &previous {
            previous_digests.push(row.try_get::<String, _>("token_digest")?);
            if let Some(started_at) = row.try_get::<Option<NaiveDateTime>, _>("started_at")? {
                carried = Some(carried.map_or(started_at, |current| current.max(started_at)));
            }
        }
        if !previous_digests.is_empty() {
            sqlx::query(
                r#"DELETE FROM work_activity_start_tokens
                   WHERE "tokenDigest" = ANY($1) AND "userId" = $2"#,
            )
            .bind(&previous_digests)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        }
        let sealed = seal_secret(encryption_key, &start_record_id(&digest), token);
        sqlx::query(
            r#"INSERT INTO work_activity_start_tokens
                 ("tokenDigest", "userId", "sessionId", ciphertext, "startedAt", "createdAt")
               VALUES ($1,$2,$3,$4,$5,$6)
               ON CONFLICT ("tokenDigest") DO UPDATE
                 SET "userId" = EXCLUDED."userId",
                     "sessionId" = EXCLUDED."sessionId",
                     "createdAt" = EXCLUDED."createdAt""#,
        )
        .bind(&digest)
        .bind(user_id)
        .bind(session_id)
        .bind(&sealed)
        .bind(carried)
        .bind(naive(now))
        .execute(&mut *tx)
        .await?;
    }
    let extras = sqlx::query(
        r#"SELECT "tokenDigest" AS token_digest FROM work_activity_start_tokens
           WHERE "userId" = $1 ORDER BY "createdAt" DESC
           OFFSET $2"#,
    )
    .bind(user_id)
    .bind(MAX_CARDS_PER_USER)
    .fetch_all(&mut *tx)
    .await?;
    let extra_digests: Vec<String> = extras
        .iter()
        .map(|row| row.try_get::<String, _>("token_digest"))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !extra_digests.is_empty() {
        sqlx::query(
            r#"DELETE FROM work_activity_start_tokens
               WHERE "tokenDigest" = ANY($1) AND "userId" = $2"#,
        )
        .bind(&extra_digests)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// A user's live status cards (TS `sync`'s card load).
pub async fn load_cards(pool: &PgPool, user_id: &str) -> Result<Vec<CardRow>> {
    let mut tx = system_tx::begin(
        pool,
        "load a user's live status cards",
        Isolation::ReadCommitted,
    )
    .await?;
    let rows = sqlx::query(
        r#"SELECT "tokenDigest", "userId", "sessionId", ciphertext,
                  "lastState", "lastWaiting"
           FROM work_activity_tokens WHERE "userId" = $1"#,
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    rows.iter().map(card_of).collect()
}

/// A user's phones for live status cards (TS `sync`'s load).
pub async fn load_starts(pool: &PgPool, user_id: &str) -> Result<Vec<StartRow>> {
    let mut tx = system_tx::begin(
        pool,
        "load a user's phones for live status cards",
        Isolation::ReadCommitted,
    )
    .await?;
    let rows = sqlx::query(
        r#"SELECT "tokenDigest", "userId", "sessionId", ciphertext, "startedAt" AS started_at
           FROM work_activity_start_tokens WHERE "userId" = $1"#,
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(StartRow {
            token_digest: row.try_get("tokenDigest")?,
            user_id: row.try_get("userId")?,
            session_id: row.try_get("sessionId")?,
            ciphertext: row.try_get("ciphertext")?,
            started_at: row
                .try_get::<Option<NaiveDateTime>, _>("started_at")?
                .map(utc),
        });
    }
    Ok(out)
}

/// Drop one card (TS "drop a live status card").
pub async fn delete_card(pool: &PgPool, token_digest: &str, user_id: &str) -> Result<()> {
    let mut tx =
        system_tx::begin(pool, "drop a live status card", Isolation::ReadCommitted).await?;
    sqlx::query(
        r#"DELETE FROM work_activity_tokens
           WHERE "tokenDigest" = $1 AND "userId" = $2"#,
    )
    .bind(token_digest)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Forget a phone Apple no longer knows (TS start `invalid`).
pub async fn delete_start(
    pool: &PgPool,
    token_digest: &str,
    user_id: &str,
    session_id: &str,
) -> Result<()> {
    let mut tx = system_tx::begin(
        pool,
        "forget a phone Apple no longer knows",
        Isolation::ReadCommitted,
    )
    .await?;
    sqlx::query(
        r#"DELETE FROM work_activity_start_tokens
           WHERE "tokenDigest" = $1 AND "userId" = $2 AND "sessionId" = $3"#,
    )
    .bind(token_digest)
    .bind(user_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Record a delivered card update, only while this user
/// still owns the card (TS `sync`'s `sent` branch).
pub async fn record_card_update(
    pool: &PgPool,
    token_digest: &str,
    user_id: &str,
    digest: &str,
    waiting: i32,
) -> Result<()> {
    let mut tx = system_tx::begin(
        pool,
        "record a live status card update",
        Isolation::ReadCommitted,
    )
    .await?;
    sqlx::query(
        r#"UPDATE work_activity_tokens
           SET "lastState" = $1, "lastWaiting" = $2
           WHERE "tokenDigest" = $3 AND "userId" = $4"#,
    )
    .bind(digest)
    .bind(waiting)
    .bind(token_digest)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// A session ended (TS `endSession` without replacement):
/// start rows go; cards move to `ended:<session>`, which no
/// session has, so the next sync ends them with its usual
/// retries. The caller publishes `work-activity:<user>`.
pub async fn session_ended(pool: &PgPool, user_id: &str, session_id: &str) -> Result<()> {
    let mut tx = system_tx::begin(
        pool,
        "stop starting live status cards for a session",
        Isolation::ReadCommitted,
    )
    .await?;
    sqlx::query(
        r#"DELETE FROM work_activity_start_tokens
           WHERE "userId" = $1 AND "sessionId" = $2"#,
    )
    .bind(user_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE work_activity_tokens SET "sessionId" = $1
           WHERE "userId" = $2 AND "sessionId" = $3"#,
    )
    .bind(format!("ended:{session_id}"))
    .bind(user_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// A session was replaced (TS `endSession` with replacement):
/// both tables move to the new session.
pub async fn session_replaced(
    pool: &PgPool,
    user_id: &str,
    session_id: &str,
    next_session_id: &str,
) -> Result<()> {
    let mut tx = system_tx::begin(
        pool,
        "move live status cards to a replacement session",
        Isolation::ReadCommitted,
    )
    .await?;
    sqlx::query(
        r#"UPDATE work_activity_tokens SET "sessionId" = $1
           WHERE "userId" = $2 AND "sessionId" = $3"#,
    )
    .bind(next_session_id)
    .bind(user_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE work_activity_start_tokens SET "sessionId" = $1
           WHERE "userId" = $2 AND "sessionId" = $3"#,
    )
    .bind(next_session_id)
    .bind(user_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Which of the given sessions still live for this person
/// (TS `sync`'s session check): this person's, not expired
/// at `now`.
pub async fn live_sessions(
    pool: &PgPool,
    user_id: &str,
    session_ids: &[String],
    now: DateTime<Utc>,
) -> Result<HashSet<String>> {
    let mut tx = system_tx::begin(
        pool,
        "check the sessions behind a user's cards",
        Isolation::ReadCommitted,
    )
    .await?;
    let rows = sqlx::query(
        r#"SELECT id FROM "session"
           WHERE id = ANY($1) AND "userId" = $2 AND "expiresAt" > $3"#,
    )
    .bind(session_ids)
    .bind(user_id)
    .bind(naive(now))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut out = HashSet::new();
    for row in &rows {
        out.insert(row.try_get::<String, _>("id")?);
    }
    Ok(out)
}

/// Claim a card start (TS `startCards`): update `startedAt`
/// from the value read to `claimed_at`, returning the stored
/// value (`RETURNING`, so the millisecond-rounded value is
/// what a release compares against). `None` means somebody
/// else claimed it first.
pub async fn claim_start(
    pool: &PgPool,
    token_digest: &str,
    user_id: &str,
    session_id: &str,
    previous: Option<DateTime<Utc>>,
    claimed_at: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    let mut tx = system_tx::begin(
        pool,
        "claim a live status card start",
        Isolation::ReadCommitted,
    )
    .await?;
    let row = sqlx::query(
        r#"UPDATE work_activity_start_tokens SET "startedAt" = $1
           WHERE "tokenDigest" = $2 AND "userId" = $3 AND "sessionId" = $4
             AND "startedAt" IS NOT DISTINCT FROM $5
           RETURNING "startedAt" AS started_at"#,
    )
    .bind(naive(claimed_at))
    .bind(token_digest)
    .bind(user_id)
    .bind(session_id)
    .bind(previous.map(naive))
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    match row {
        Some(row) => Ok(Some(utc(row.try_get::<NaiveDateTime, _>("started_at")?))),
        None => Ok(None),
    }
}

/// Release a claimed start that did not go through (TS
/// `startCards` unavailable branch): put the old `startedAt`
/// back, only if the row still holds the claimed value.
pub async fn release_start(
    pool: &PgPool,
    token_digest: &str,
    user_id: &str,
    session_id: &str,
    claimed: DateTime<Utc>,
    previous: Option<DateTime<Utc>>,
) -> Result<()> {
    let mut tx = system_tx::begin(
        pool,
        "release a live status card start",
        Isolation::ReadCommitted,
    )
    .await?;
    sqlx::query(
        r#"UPDATE work_activity_start_tokens SET "startedAt" = $1
           WHERE "tokenDigest" = $2 AND "userId" = $3 AND "sessionId" = $4
             AND "startedAt" = $5"#,
    )
    .bind(previous.map(naive))
    .bind(token_digest)
    .bind(user_id)
    .bind(session_id)
    .bind(naive(claimed))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Open a card's token for a push (TS `encryption.load`).
pub fn open_card_token(encryption_key: &str, card: &CardRow) -> Result<String> {
    open_secret(
        encryption_key,
        &card_record_id(&card.token_digest),
        &card.ciphertext,
    )
    .map_err(|error| DbError::Message(error.to_string()))
}

/// Open a start phone's token for a push.
pub fn open_start_token(encryption_key: &str, phone: &StartRow) -> Result<String> {
    open_secret(
        encryption_key,
        &start_record_id(&phone.token_digest),
        &phone.ciphertext,
    )
    .map_err(|error| DbError::Message(error.to_string()))
}

/// Publish the work-activity signal for one person on
/// `rakazo_events` (topic `work-activity:<userId>`, empty
/// payload): the worker follower syncs that person. Never
/// fails the caller.
pub async fn publish_work_activity(pool: &PgPool, user_id: &str) {
    let envelope = serde_json::json!({
        "topic": format!("work-activity:{user_id}"),
        "payload": "",
    })
    .to_string();
    let notify = sqlx::query("SELECT pg_notify('rakazo_events', $1)")
        .bind(envelope)
        .execute(pool);
    match tokio::time::timeout(crate::error::CHECKOUT_TIMEOUT, notify).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::warn!(class = "notification", error = %error, "work activity signal not published");
        }
        Err(_elapsed) => {
            tracing::warn!(
                class = "notification",
                timeout_secs = crate::error::CHECKOUT_TIMEOUT.as_secs(),
                "work activity signal timed out"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rakazo_contracts::work_activity::WorkActivityRow;

    #[test]
    fn state_digest_matches_typescript_with_one_fixed_example() {
        // Oracle: node crypto createHmac("sha256","test-key") over
        // JSON.stringify of the same state.
        let state = WorkActivityState {
            count: 2,
            waiting: 1,
            rows: vec![
                WorkActivityRow {
                    status: "waiting".to_owned(),
                    title: "Helper".to_owned(),
                    line: String::new(),
                    space_id: "sp1".to_owned(),
                    bot_id: Some("b1".to_owned()),
                    group_id: None,
                },
                WorkActivityRow {
                    status: "working".to_owned(),
                    title: "Pal".to_owned(),
                    line: "writing tests".to_owned(),
                    space_id: "sp1".to_owned(),
                    bot_id: None,
                    group_id: Some("g1".to_owned()),
                },
            ],
        };
        assert_eq!(
            state_digest(&state, "test-key"),
            "880146d3e86d1ecfa454eda465aeacd29682074948b3f8c3b4824a58908d9c95"
        );
        assert_eq!(
            state_digest(&WorkActivityState::default(), "test-key"),
            "e260e133843c4dd4046717136cc5cd323196268b12a11d7c06d1ff3d1bc4070e"
        );
    }
}
