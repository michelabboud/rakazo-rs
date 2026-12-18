//! Phone-call rows (MTG-16): the call and its line, with the
//! sealed columns of `content-encryption.ts` (`toNumber`,
//! `toLabel`, `goal`, `outcome` hidden text; `facts` and
//! `transcript` sealed JSON with no plaintext keys), the
//! daily-limit advisory lock, transcript appends under the row
//! lock, and the finish transaction (row, card, recover-job
//! removal, and bar a paused space the wake task and run).
//! TS source: `phone-call-service.ts` and `phone-call-cards.ts`.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_auth::content_crypto::{ContentLocation, DataKey};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::telephony::{
    CallEndReason, CallStatus, PhoneCallFact, PhoneCallLine, PHONE_CALL_MAX_LINES,
};

use crate::error::{DbError, Result};

/// SHA-256 hex of a media token (TS `hashToken`).
pub fn hash_token(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

/// Whether `token` is the call's current media secret
/// (constant-time over the decoded hashes).
pub fn token_matches(token: &str, stored_hash: &str) -> bool {
    let given = hash_token(token);
    given.len() == stored_hash.len()
        && given
            .bytes()
            .zip(stored_hash.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The call id derived from an approved effect key
/// (SHA-256 of `place_call:<key>`, formed as a UUID).
pub fn call_id_for(effect_key: &str) -> String {
    let digest = hex(&Sha256::digest(format!("place_call:{effect_key}").as_bytes()));
    format!(
        "{}-{}-4{}-8{}-{}",
        &digest[0..8],
        &digest[8..12],
        &digest[13..16],
        &digest[17..20],
        &digest[20..32]
    )
}

/// The lease key one call holder owns (`phone-call:<id>`).
pub fn lease_key(call_id: &str) -> String {
    format!("phone-call:{call_id}")
}

/// The realtime topic a call's holder listens on.
pub fn topic(call_id: &str) -> String {
    format!("phone-call:{call_id}")
}

/// The recover job's replace key.
pub fn recover_job_key(call_id: &str) -> String {
    format!("phone_call.recover:{call_id}")
}

/// The recover job for one call, due at `available_at`.
pub fn recover_job(call_id: &str, available_at: DateTime<Utc>) -> crate::queue::Job {
    crate::queue::Job {
        name: "phone_call.recover".to_owned(),
        payload: serde_json::json!({ "callId": call_id }),
        queue_name: None,
        available_at: Some(available_at),
        max_attempts: None,
        replace_key: Some(recover_job_key(call_id)),
    }
}

fn location(column: &str, row_id: &str, owner_user_id: &str) -> ContentLocation {
    ContentLocation {
        table: "phone_calls".to_owned(),
        column: column.to_owned(),
        row_id: row_id.to_owned(),
        owner: owner_user_id.to_owned(),
    }
}

pub type Ring<'a> = Option<&'a Arc<ContentKeyRing>>;

fn space_key(ring: Ring<'_>, space_id: &str) -> Option<DataKey> {
    ring.and_then(|ring| ring.current_for_space(space_id))
}

fn seal_text_col(
    ring: Ring<'_>,
    space_id: &str,
    column: &str,
    row_id: &str,
    owner: &str,
    value: &str,
) -> String {
    match space_key(ring, space_id) {
        Some(key) => rakazo_auth::content_crypto::seal_text(
            &key,
            &location(column, row_id, owner),
            value,
        ),
        None => value.to_owned(),
    }
}

fn open_text_col(
    ring: Ring<'_>,
    space_id: &str,
    column: &str,
    row_id: &str,
    owner: &str,
    value: &str,
) -> Result<String> {
    match ring {
        Some(ring) => rakazo_auth::content_rows::open_prompt_text(
            ring,
            &location(column, row_id, owner),
            space_id,
            value,
        )
        .map_err(|error| DbError::Message(format!("phone call {column}: {error}"))),
        None => Ok(value.to_owned()),
    }
}

fn seal_json_col(
    ring: Ring<'_>,
    space_id: &str,
    column: &str,
    row_id: &str,
    owner: &str,
    value: &Value,
) -> Value {
    match space_key(ring, space_id) {
        Some(key) => rakazo_auth::content_crypto::seal_json(
            value,
            &HashSet::new(),
            &|plain| {
                rakazo_auth::content_crypto::seal_text(
                    &key,
                    &location(column, row_id, owner),
                    plain,
                )
            },
        ),
        None => value.clone(),
    }
}

fn open_json_col(
    ring: Ring<'_>,
    space_id: &str,
    column: &str,
    row_id: &str,
    owner: &str,
    value: &Value,
) -> Result<Value> {
    match ring {
        Some(ring) => rakazo_auth::content_rows::open_json_located(
            ring,
            &location(column, row_id, owner),
            space_id,
            value,
        )
        .map_err(|error| DbError::Message(format!("phone call {column}: {error}"))),
        None => Ok(value.clone()),
    }
}

/// Read a sealed transcript or facts column into typed values.
/// An unreadable column is an error (MTG-16 H18), never a silent
/// empty list.
pub fn parse_lines(value: &Value) -> Result<Vec<PhoneCallLine>> {
    let lines: Vec<PhoneCallLine> = serde_json::from_value(value.clone())
        .map_err(|error| DbError::Message(format!("phone call transcript: {error}")))?;
    Ok(lines)
}

/// Read a sealed facts column into typed values.
pub fn parse_facts(value: &Value) -> Result<Vec<PhoneCallFact>> {
    let facts: Vec<PhoneCallFact> = serde_json::from_value(value.clone())
        .map_err(|error| DbError::Message(format!("phone call facts: {error}")))?;
    Ok(facts)
}

/// One phone line: a user's own number on a provider account.
#[derive(Clone, Debug)]
pub struct PhoneLine {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
    pub provider: String,
    pub external_id: String,
    pub number: String,
}

/// One phone call with its sealed columns opened.
#[derive(Clone, Debug)]
pub struct PhoneCallRow {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub thread_id: String,
    pub run_id: String,
    pub line_id: Option<String>,
    pub provider: String,
    pub external_id: Option<String>,
    pub to_number: String,
    pub to_label: String,
    pub goal: String,
    pub facts: Vec<PhoneCallFact>,
    pub language: Option<String>,
    pub status: String,
    pub end_reason: Option<String>,
    pub outcome: Option<String>,
    pub transcript: Vec<PhoneCallLine>,
    pub stream_token_hash: String,
    pub max_seconds: i32,
    pub connected_at: Option<NaiveDateTime>,
    pub ended_at: Option<NaiveDateTime>,
    pub created_at: NaiveDateTime,
}

impl PhoneCallRow {
    pub fn status_enum(&self) -> Option<CallStatus> {
        CallStatus::parse(&self.status)
    }

    pub fn end_reason_enum(&self) -> Option<CallEndReason> {
        self.end_reason.as_deref().and_then(CallEndReason::parse)
    }
}

const CALL_COLUMNS: &str = r#"id, "spaceId", "userId", "botId", "threadId", "runId",
    "lineId", provider, "externalId", "toNumber", "toLabel", goal, facts,
    language, status, "endReason", outcome, transcript, "streamTokenHash",
    "maxSeconds", "connectedAt", "endedAt", "createdAt""#;

fn from_row(row: &sqlx::postgres::PgRow, ring: Ring<'_>) -> Result<PhoneCallRow> {
    let id: String = row.try_get("id")?;
    let space_id: String = row.try_get("spaceId")?;
    let user_id: String = row.try_get("userId")?;
    let to_number = open_text_col(ring, &space_id, "toNumber", &id, &user_id, &row.try_get::<String, _>("toNumber")?)?;
    let to_label = open_text_col(ring, &space_id, "toLabel", &id, &user_id, &row.try_get::<String, _>("toLabel")?)?;
    let goal = open_text_col(ring, &space_id, "goal", &id, &user_id, &row.try_get::<String, _>("goal")?)?;
    let outcome: Option<String> = row.try_get("outcome")?;
    let outcome = match outcome {
        Some(text) => Some(open_text_col(ring, &space_id, "outcome", &id, &user_id, &text)?),
        None => None,
    };
    let facts_raw: Value = row.try_get("facts")?;
    let facts = parse_facts(&open_json_col(ring, &space_id, "facts", &id, &user_id, &facts_raw)?)?;
    let transcript_raw: Value = row.try_get("transcript")?;
    let transcript = parse_lines(&open_json_col(
        ring,
        &space_id,
        "transcript",
        &id,
        &user_id,
        &transcript_raw,
    )?)?;
    Ok(PhoneCallRow {
        id,
        space_id,
        user_id,
        bot_id: row.try_get("botId")?,
        thread_id: row.try_get("threadId")?,
        run_id: row.try_get("runId")?,
        line_id: row.try_get("lineId")?,
        provider: row.try_get("provider")?,
        external_id: row.try_get("externalId")?,
        to_number,
        to_label,
        goal,
        facts,
        language: row.try_get("language")?,
        status: row.try_get("status")?,
        end_reason: row.try_get("endReason")?,
        outcome,
        transcript,
        stream_token_hash: row.try_get("streamTokenHash")?,
        max_seconds: row.try_get("maxSeconds")?,
        connected_at: row.try_get("connectedAt")?,
        ended_at: row.try_get("endedAt")?,
        created_at: row.try_get("createdAt")?,
    })
}

async fn find_where(
    conn: &mut PgConnection,
    ring: Ring<'_>,
    where_clause: &str,
    bind_id: &str,
) -> Result<Option<PhoneCallRow>> {
    let sql = format!("SELECT {CALL_COLUMNS} FROM phone_calls WHERE {where_clause}");
    let query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(bind_id);
    let row = query.fetch_optional(&mut *conn).await?;
    row.as_ref().map(|r| from_row(r, ring)).transpose()
}

/// The user's line on a provider, when one was bought.
pub async fn find_line(
    conn: &mut PgConnection,
    user_id: &str,
    provider: &str,
) -> Result<Option<PhoneLine>> {
    let row = sqlx::query(
        r#"SELECT id, "spaceId", "userId", provider, "externalId", number
             FROM phone_lines WHERE "userId" = $1 AND provider = $2"#,
    )
    .bind(user_id)
    .bind(provider)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(line_from_row).transpose()
}

fn line_from_row(row: &sqlx::postgres::PgRow) -> Result<PhoneLine> {
    Ok(PhoneLine {
        id: row.try_get("id")?,
        space_id: row.try_get("spaceId")?,
        user_id: row.try_get("userId")?,
        provider: row.try_get("provider")?,
        external_id: row.try_get("externalId")?,
        number: row.try_get("number")?,
    })
}

/// How many lines the deployment owns on a provider.
pub async fn count_lines(conn: &mut PgConnection, provider: &str) -> Result<i64> {
    let count: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM phone_lines WHERE provider = $1"#)
        .bind(provider)
        .fetch_one(&mut *conn)
        .await?;
    Ok(count)
}

/// Record a bought line. A unique race (another call bought
/// first) surfaces as a database error for the caller to settle.
pub async fn insert_line(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    provider: &str,
    external_id: &str,
    number: &str,
) -> Result<PhoneLine> {
    let id = crate::chat_blocks::new_id("pline");
    let row = sqlx::query(
        r#"INSERT INTO phone_lines (id, "spaceId", "userId", provider, "externalId", number, "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, clock_timestamp())
           RETURNING id, "spaceId", "userId", provider, "externalId", number"#,
    )
    .bind(&id)
    .bind(space_id)
    .bind(user_id)
    .bind(provider)
    .bind(external_id)
    .bind(number)
    .fetch_one(&mut *conn)
    .await?;
    line_from_row(&row)
}

/// Calls the person placed after `since`, in every space.
pub async fn count_calls_since(
    conn: &mut PgConnection,
    user_id: &str,
    since: NaiveDateTime,
) -> Result<i64> {
    let count: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM phone_calls WHERE "userId" = $1 AND "createdAt" > $2"#,
    )
    .bind(user_id)
    .bind(since)
    .fetch_one(&mut *conn)
    .await?;
    Ok(count)
}

/// Take the per-person daily lock inside a transaction
/// (advisory pair form, TS `advisoryLock(tx, "phone-call-daily", userId)`).
pub async fn daily_lock(conn: &mut PgConnection, user_id: &str) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('phone-call-daily'), hashtext($1))")
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Whether a holder's lease is still live.
pub async fn lease_live(pool: &PgPool, key: &str) -> Result<bool> {
    let rows = sqlx::query(r#"SELECT 1 FROM "leases" WHERE "key" = $1 AND "expiresAt" > clock_timestamp()"#)
        .bind(key)
        .fetch_all(pool)
        .await?;
    Ok(!rows.is_empty())
}

/// A call by id, sealed columns opened.
pub async fn find_by_id(
    conn: &mut PgConnection,
    ring: Ring<'_>,
    id: &str,
) -> Result<Option<PhoneCallRow>> {
    find_where(conn, ring, "id = $1", id).await
}

/// A call by provider id (status callbacks).
pub async fn find_by_provider_external(
    conn: &mut PgConnection,
    ring: Ring<'_>,
    provider: &str,
    external_id: &str,
) -> Result<Option<PhoneCallRow>> {
    let sql = format!("SELECT {CALL_COLUMNS} FROM phone_calls WHERE provider = $1 AND \"externalId\" = $2");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
    .bind(provider)
    .bind(external_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(|r| from_row(r, ring)).transpose()
}

/// The caller's own call in their space (transcript, end, say).
pub async fn find_for_actor(
    conn: &mut PgConnection,
    ring: Ring<'_>,
    id: &str,
    user_id: &str,
    space_id: &str,
) -> Result<Option<PhoneCallRow>> {
    let sql = format!("SELECT {CALL_COLUMNS} FROM phone_calls WHERE id = $1 AND \"userId\" = $2 AND \"spaceId\" = $3");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
    .bind(id)
    .bind(user_id)
    .bind(space_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(|r| from_row(r, ring)).transpose()
}

/// A call as its bot reads it: same person, bot and chat.
pub async fn find_for_bot(
    conn: &mut PgConnection,
    ring: Ring<'_>,
    id: &str,
    user_id: &str,
    bot_id: &str,
    thread_id: &str,
) -> Result<Option<PhoneCallRow>> {
    let sql = format!("SELECT {CALL_COLUMNS} FROM phone_calls WHERE id = $1 AND \"userId\" = $2 AND \"botId\" = $3 AND \"threadId\" = $4");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
    .bind(id)
    .bind(user_id)
    .bind(bot_id)
    .bind(thread_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(|r| from_row(r, ring)).transpose()
}

/// What placing a call inserts.
pub struct NewPhoneCall<'a> {
    pub id: &'a str,
    pub space_id: &'a str,
    pub user_id: &'a str,
    pub bot_id: &'a str,
    pub thread_id: &'a str,
    pub run_id: &'a str,
    pub line_id: Option<&'a str>,
    pub provider: &'a str,
    pub to_number: &'a str,
    pub to_label: &'a str,
    pub goal: &'a str,
    pub facts: &'a [PhoneCallFact],
    pub language: Option<&'a str>,
    pub stream_token_hash: &'a str,
    pub max_seconds: i32,
}

/// Insert the dialing call row with sealed columns.
pub async fn insert_call(
    conn: &mut PgConnection,
    ring: Ring<'_>,
    call: &NewPhoneCall<'_>,
) -> Result<()> {
    let facts = serde_json::to_value(call.facts)
        .map_err(|error| DbError::Message(format!("phone call facts: {error}")))?;
    sqlx::query(
        r#"INSERT INTO phone_calls
             (id, "spaceId", "userId", "botId", "threadId", "runId", "lineId",
              provider, "externalId", "toNumber", "toLabel", goal, facts,
              language, status, "endReason", outcome, transcript,
              "streamTokenHash", "maxSeconds", "connectedAt", "endedAt", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NULL, $9, $10, $11, $12, $13,
                   'dialing', NULL, NULL, '[]'::jsonb, $14, $15, NULL, NULL, clock_timestamp())"#,
    )
    .bind(call.id)
    .bind(call.space_id)
    .bind(call.user_id)
    .bind(call.bot_id)
    .bind(call.thread_id)
    .bind(call.run_id)
    .bind(call.line_id)
    .bind(call.provider)
    .bind(seal_text_col(ring, call.space_id, "toNumber", call.id, call.user_id, call.to_number))
    .bind(seal_text_col(ring, call.space_id, "toLabel", call.id, call.user_id, call.to_label))
    .bind(seal_text_col(ring, call.space_id, "goal", call.id, call.user_id, call.goal))
    .bind(seal_json_col(ring, call.space_id, "facts", call.id, call.user_id, &facts))
    .bind(call.language)
    .bind(call.stream_token_hash)
    .bind(call.max_seconds)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Record the provider's id, only while none is stored.
/// Returns rows changed.
pub async fn set_external_id_if_null(
    conn: &mut PgConnection,
    id: &str,
    external_id: &str,
) -> Result<u64> {
    let done = sqlx::query(
        r#"UPDATE phone_calls SET "externalId" = $2 WHERE id = $1 AND "externalId" IS NULL"#,
    )
    .bind(id)
    .bind(external_id)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// Move a live call between connected and on hold.
pub async fn set_status_not_ended(
    conn: &mut PgConnection,
    id: &str,
    status: CallStatus,
) -> Result<u64> {
    let done = sqlx::query(
        r#"UPDATE phone_calls SET status = $2 WHERE id = $1 AND status <> 'ended'"#,
    )
    .bind(id)
    .bind(status.as_str())
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// The far end answered: only a dialing call moves. Returns
/// rows changed.
pub async fn mark_answered(
    conn: &mut PgConnection,
    id: &str,
    at: NaiveDateTime,
) -> Result<u64> {
    let done = sqlx::query(
        r#"UPDATE phone_calls SET status = 'connected', "connectedAt" = $2
             WHERE id = $1 AND status = 'dialing'"#,
    )
    .bind(id)
    .bind(at)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// Keep the call agent's summary before the line drops.
pub async fn save_outcome_not_ended(
    conn: &mut PgConnection,
    ring: Ring<'_>,
    row: &PhoneCallRow,
    outcome: &str,
) -> Result<u64> {
    let done = sqlx::query(
        r#"UPDATE phone_calls SET outcome = $2 WHERE id = $1 AND status <> 'ended'"#,
    )
    .bind(&row.id)
    .bind(seal_text_col(ring, &row.space_id, "outcome", &row.id, &row.user_id, outcome))
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// Stamp the user's end reason on a live call (the hang-up may
/// still undo it). Returns rows changed.
pub async fn set_end_reason(
    conn: &mut PgConnection,
    id: &str,
    user_id: &str,
    space_id: &str,
    reason: CallEndReason,
) -> Result<u64> {
    let done = sqlx::query(
        r#"UPDATE phone_calls SET "endReason" = $4
             WHERE id = $1 AND "userId" = $2 AND "spaceId" = $3 AND status <> 'ended'"#,
    )
    .bind(id)
    .bind(user_id)
    .bind(space_id)
    .bind(reason.as_str())
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// Take the user's end reason back after a failed hang-up.
pub async fn clear_end_reason(
    conn: &mut PgConnection,
    id: &str,
    reason: CallEndReason,
) -> Result<u64> {
    let done = sqlx::query(
        r#"UPDATE phone_calls SET "endReason" = NULL
             WHERE id = $1 AND status <> 'ended' AND "endReason" = $2"#,
    )
    .bind(id)
    .bind(reason.as_str())
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// The call's provider id, for the user's own live call.
pub async fn find_external_for_end(
    conn: &mut PgConnection,
    id: &str,
    user_id: &str,
    space_id: &str,
) -> Result<Option<String>> {
    let external: Option<Option<String>> = sqlx::query_scalar(
        r#"SELECT "externalId" FROM phone_calls
            WHERE id = $1 AND "userId" = $2 AND "spaceId" = $3"#,
    )
    .bind(id)
    .bind(user_id)
    .bind(space_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(external.flatten())
}

/// Rotate the media token (hand-over): the old holder's stream
/// cannot come back.
pub async fn rotate_token(
    conn: &mut PgConnection,
    id: &str,
    token_hash: &str,
) -> Result<()> {
    sqlx::query(r#"UPDATE phone_calls SET "streamTokenHash" = $2 WHERE id = $1"#)
        .bind(id)
        .bind(token_hash)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Room only the user's messages may use, so a long call can
/// still hear from them (TS `USER_RESERVED_LINES`).
const USER_RESERVED_LINES: usize = 50;

/// Append transcript lines under the row lock, keeping at most
/// `PHONE_CALL_MAX_LINES`. Returns the new length and how many
/// lines fit; with `live_only`, none fit once the call ended.
/// The caller owns the transaction.
pub async fn append_lines_in(
    conn: &mut PgConnection,
    ring: Ring<'_>,
    call_id: &str,
    lines: &[PhoneCallLine],
    live_only: bool,
) -> Result<(usize, usize)> {
    let row = sqlx::query(
        r#"SELECT "spaceId", "userId", status, transcript FROM phone_calls WHERE id = $1 FOR UPDATE"#,
    )
    .bind(call_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok((0, 0));
    };
    let space_id: String = row.try_get("spaceId")?;
    let user_id: String = row.try_get("userId")?;
    let status: String = row.try_get("status")?;
    let raw: Value = row.try_get("transcript")?;
    let current = parse_lines(&open_json_col(ring, &space_id, "transcript", call_id, &user_id, &raw)?)?;
    if live_only && status == "ended" {
        return Ok((current.len(), 0));
    }
    let mut next = current.clone();
    for line in lines {
        let room = PHONE_CALL_MAX_LINES
            - if line.speaker == rakazo_core::telephony::LineSpeaker::User {
                0
            } else {
                USER_RESERVED_LINES
            };
        if next.len() < room {
            next.push(line.clone());
        }
    }
    let added = next.len() - current.len();
    if added > 0 {
        let value = serde_json::to_value(&next)
            .map_err(|error| DbError::Message(format!("phone call transcript: {error}")))?;
        let sealed = seal_json_col(ring, &space_id, "transcript", call_id, &user_id, &value);
        sqlx::query(r#"UPDATE phone_calls SET transcript = $2::jsonb WHERE id = $1"#)
            .bind(call_id)
            .bind(&sealed)
            .execute(&mut *conn)
            .await?;
    }
    Ok((next.len(), added))
}

/// What a finish landed.
pub struct FinishOutcome {
    pub thread_id: String,
    pub card_seq: Option<i32>,
    pub wake_run_id: Option<String>,
}

/// End the call once, in one transaction: lock thread, then
/// call; keep a reason already stored; a `completed` within
/// 5 s of the limit becomes `time_limit`; the card ends with
/// the call; the recover job is removed; and, unless `wake` is
/// false, the wake task and run are created. A paused space
/// refuses the run insert (RKZ01): the caller retries with
/// `wake: false`, the intended MTG-16 H16 difference. Returns
/// `None` when the call is gone or already ended.
#[allow(clippy::too_many_arguments)]
pub async fn finish(
    pool: &PgPool,
    ring: Ring<'_>,
    call_id: &str,
    reason: CallEndReason,
    outcome: Option<&str>,
    duration_seconds: Option<i64>,
    wake: bool,
    prompt_for: &(dyn Fn(&str, &str, CallEndReason) -> String + Sync),
) -> Result<Option<FinishOutcome>> {
    let mut tx = pool.begin().await?;
    let target_thread: Option<String> =
        sqlx::query_scalar(r#"SELECT "threadId" FROM phone_calls WHERE id = $1"#)
            .bind(call_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(thread_id) = target_thread else {
        tx.rollback().await?;
        return Ok(None);
    };
    sqlx::query(r#"SELECT id FROM threads WHERE id = $1 FOR UPDATE"#)
        .bind(&thread_id)
        .execute(&mut *tx)
        .await?;
    let locked_sql = format!("SELECT {CALL_COLUMNS} FROM phone_calls WHERE id = $1 FOR UPDATE");
    let locked = sqlx::query(sqlx::AssertSqlSafe(locked_sql.as_str()))
        .bind(call_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(locked) = locked else {
        tx.rollback().await?;
        return Ok(None);
    };
    let call = from_row(&locked, ring)?;
    if call.status == "ended" {
        tx.rollback().await?;
        return Ok(None);
    }
    let outcome_text = outcome
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .or_else(|| call.outcome.clone());
    let duration = duration_seconds.or_else(|| {
        call.connected_at
            .map(|at| (Utc::now().naive_utc() - at).num_seconds().max(0))
    });
    let cut = reason == CallEndReason::Completed
        && duration.unwrap_or(0) >= i64::from(call.max_seconds) - 5;
    let final_reason = call
        .end_reason_enum()
        .unwrap_or(if cut {
            CallEndReason::TimeLimit
        } else {
            reason
        });
    let ended_at = Utc::now().naive_utc();
    let sealed_outcome = outcome_text.as_deref().map(|text| {
        seal_text_col(ring, &call.space_id, "outcome", &call.id, &call.user_id, text)
    });
    sqlx::query(
        r#"UPDATE phone_calls SET status = 'ended', "endReason" = $2, outcome = $3, "endedAt" = $4 WHERE id = $1"#,
    )
    .bind(call_id)
    .bind(final_reason.as_str())
    .bind(sealed_outcome)
    .bind(ended_at)
    .execute(&mut *tx)
    .await?;
    crate::queue::PgJobQueue::cancel_in(&mut tx, &recover_job_key(call_id)).await?;
    let card = crate::phone_call_cards::change_in(
        &mut tx,
        ring,
        &call.space_id,
        call_id,
        &thread_id,
        true,
        &|block| {
            let mut next = block.clone();
            if let Some(object) = next.as_object_mut() {
                let outcome_value = outcome_text.clone();
                let duration_value = duration;
                object.remove("question");
                object.insert("status".to_owned(), Value::String("ended".to_owned()));
                object.insert(
                    "endReason".to_owned(),
                    Value::String(final_reason.as_str().to_owned()),
                );
                match outcome_value {
                    Some(text) => {
                        object.insert("outcome".to_owned(), Value::String(text));
                    }
                    None => {
                        object.remove("outcome");
                    }
                }
                match duration_value {
                    Some(seconds) => {
                        object.insert("durationSeconds".to_owned(), serde_json::json!(seconds));
                    }
                    None => {
                        object.remove("durationSeconds");
                    }
                }
            }
            Some(next)
        },
    )
    .await?;
    let mut wake_run_id = None;
    if wake {
        let prompt = prompt_for(call_id, &call.to_label, final_reason);
        wake_run_id = Some(create_wake_run_in(&mut tx, ring, &call, &prompt).await?);
    }
    tx.commit().await?;
    Ok(Some(FinishOutcome {
        thread_id,
        card_seq: card.map(|(_, seq)| seq),
        wake_run_id,
    }))
}

/// The wake task and run for a finished call (trigger
/// `phone_call`, nonce `phone-call-wake:<id>`), with the
/// mirror row. The caller holds the finish transaction, so a
/// paused-space refusal (RKZ01) rolls the whole end back for
/// the caller's no-wake retry.
pub async fn create_wake_run_in(
    conn: &mut PgConnection,
    ring: Ring<'_>,
    call: &PhoneCallRow,
    prompt: &str,
) -> Result<String> {
    let task_id = crate::chat_blocks::new_id("task");
    // tasks.prompt seals under its own table location, not phone_calls.
    let sealed_prompt = match space_key(ring, &call.space_id) {
        Some(key) => rakazo_auth::content_crypto::seal_text(
            &key,
            &ContentLocation {
                table: "tasks".to_owned(),
                column: "prompt".to_owned(),
                row_id: task_id.clone(),
                owner: call.thread_id.clone(),
            },
            prompt,
        ),
        None => prompt.to_owned(),
    };
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', clock_timestamp(), clock_timestamp())"#,
    )
    .bind(&task_id)
    .bind(&call.space_id)
    .bind(&call.bot_id)
    .bind(&call.thread_id)
    .bind(&call.user_id)
    .bind(&sealed_prompt)
    .execute(&mut *conn)
    .await?;
    let run_id = crate::chat_blocks::new_id("run");
    let nonce = format!("phone-call-wake:{}", call.id);
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
               status, trigger, "clientNonce", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', 'phone_call', $7, clock_timestamp(), clock_timestamp())"#,
    )
    .bind(&run_id)
    .bind(&call.space_id)
    .bind(&call.bot_id)
    .bind(&call.thread_id)
    .bind(&task_id)
    .bind(&call.user_id)
    .bind(&nonce)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        r#"INSERT INTO rakazo_runs
             (run_id, bot_id, thread_id, prompt, status, status_history, task_id,
              space_id, user_id, created_at, updated_at, trigger)
           VALUES ($1, $2, $3, $4, 'queued', '["queued"]'::jsonb, $5, $6, $7,
                   clock_timestamp(), clock_timestamp(), 'phone_call')"#,
    )
    .bind(&run_id)
    .bind(&call.bot_id)
    .bind(&call.thread_id)
    .bind(prompt)
    .bind(&task_id)
    .bind(&call.space_id)
    .bind(&call.user_id)
    .execute(&mut *conn)
    .await?;
    Ok(run_id)
}
