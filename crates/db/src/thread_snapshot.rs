//! Thread snapshot reads (ORG-31 steps 2-3): the runs,
//! live events, failure clamp, retry question and viewed
//! computer a `threads/get` answer is picked from. TS
//! source: `apps/api/src/threads/thread-snapshot.ts`,
//! `thread-retry.ts` and `computers/computer-status.ts`.
//! The message page itself is read by the shipped
//! `PgStore::thread_messages` in the api crate.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};

use crate::content_read::{ContentReadError, ContentSource, open_json};
use crate::group_rows::send_keyring;
use crate::system_tx::{self, Isolation};

/// The snapshot refusals: a missing target is the 404.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("Resource not found")]
    NotFound,
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub type SnapshotResult<T> = Result<T, SnapshotError>;

const ACTIVE_STATUSES: &[&str] = &[
    "queued",
    "leased",
    "running",
    "waiting_input",
    "waiting_takeover",
];

const TERMINAL_STATUSES: &[&str] = &["failed", "completed", "cancelled"];

const LIVE_EVENT_TYPES: &[&str] = &[
    "thread.progress",
    "thread.subagent",
    "run.waiting_input",
    "computer.takeover.requested",
    "agent.tool.called",
    "agent.tool.completed",
];

/// One run row as the snapshot picks and maps it.
#[derive(Clone, Debug)]
pub struct RunRow {
    pub id: String,
    pub user_id: String,
    pub bot_id: String,
    pub thread_id: String,
    pub task_id: String,
    pub status: String,
    pub trigger: String,
    pub routine_id: Option<String>,
    pub routine_name: Option<String>,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub error: Option<String>,
    pub source_message_id: Option<String>,
    pub retry_of_run_id: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const RUN_SELECT: &str = r#"SELECT r.id, r."userId", r."botId", r."threadId", r."taskId",
       r.status, r.trigger, r."routineId", rt.name AS routine_name,
       r."modelProvider", r."modelId", r.error, r."sourceMessageId",
       r."retryOfRunId", r."startedAt", r."completedAt", r."createdAt", r."updatedAt"
FROM runs r LEFT JOIN routines rt ON rt.id = r."routineId""#;

fn naive(value: NaiveDateTime) -> DateTime<Utc> {
    value.and_utc()
}

fn naive_opt(value: Option<NaiveDateTime>) -> Option<DateTime<Utc>> {
    value.map(naive)
}

fn row_to_run(row: &sqlx::postgres::PgRow) -> SnapshotResult<RunRow> {
    Ok(RunRow {
        id: row.try_get("id")?,
        user_id: row.try_get("userId")?,
        bot_id: row.try_get("botId")?,
        thread_id: row.try_get("threadId")?,
        task_id: row.try_get("taskId")?,
        status: row.try_get("status")?,
        trigger: row.try_get("trigger")?,
        routine_id: row.try_get("routineId")?,
        routine_name: row.try_get("routine_name").unwrap_or_default(),
        model_provider: row.try_get("modelProvider")?,
        model_id: row.try_get("modelId")?,
        error: row.try_get("error")?,
        source_message_id: row.try_get("sourceMessageId")?,
        retry_of_run_id: row.try_get("retryOfRunId")?,
        started_at: naive_opt(row.try_get("startedAt")?),
        completed_at: naive_opt(row.try_get("completedAt")?),
        created_at: naive(row.try_get("createdAt")?),
        updated_at: naive(row.try_get("updatedAt")?),
    })
}

/// Take the thread's share lock so the cursor and the
/// fields a thread event can change read from one commit.
pub async fn lock_thread_share(
    tx: &mut PgConnection,
    thread_id: &str,
) -> SnapshotResult<()> {
    sqlx::query(r#"SELECT id FROM threads WHERE id = $1 FOR SHARE"#)
        .bind(thread_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Begin a snapshot transaction (the thread lock comes first).
pub async fn begin_snapshot(
    pool: &PgPool,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, SnapshotError> {
    Ok(system_tx::begin(pool, "read a thread snapshot", Isolation::ReadCommitted).await?)
}

/// The cursor: the newest event seq, or -1 (B6).
pub async fn thread_cursor(
    conn: &mut PgConnection,
    thread_id: &str,
) -> SnapshotResult<i64> {
    let seq: Option<i32> = sqlx::query_scalar(
        r#"SELECT seq FROM events WHERE "threadId" = $1 ORDER BY seq DESC LIMIT 1"#,
    )
    .bind(thread_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(i64::from(seq.unwrap_or(-1)))
}

/// The newest page's message count guard for export is
/// the caller's; this counts the thread's messages (X2).
pub async fn thread_message_count(
    pool: &PgPool,
    thread_id: &str,
) -> SnapshotResult<i64> {
    let count: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM messages WHERE "threadId" = $1"#,
    )
    .bind(thread_id)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// A bot chat's active runs (B3): the bot's runs in this
/// thread, plus its waiting helper runs started from
/// here; background ticket work stays off unless waiting.
pub async fn bot_active_runs(
    conn: &mut PgConnection,
    bot_id: &str,
    thread_id: &str,
) -> SnapshotResult<Vec<RunRow>> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{RUN_SELECT} WHERE r.\"botId\" = $1 AND r.status = ANY($2)
           AND (r.trigger <> ALL($3) OR r.status IN ('waiting_input', 'waiting_takeover'))
           AND (r.\"threadId\" = $4 OR (r.trigger = $5 AND r.status = 'waiting_input'
                AND EXISTS (SELECT 1 FROM messages m
                            WHERE m.id = r.\"sourceMessageId\" AND m.\"threadId\" = $4)))
           ORDER BY r.\"createdAt\" DESC, r.id DESC"
    )))
    .bind(bot_id)
    .bind(ACTIVE_STATUSES)
    .bind(rakazo_core::runs::run_state::BACKGROUND_RUN_TRIGGERS)
    .bind(thread_id)
    .bind(rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(row_to_run).collect()
}

/// The newest active-or-failed run of the bot in this
/// thread (B3's busy-or-failed fallthrough).
pub async fn bot_busy_or_failed(
    conn: &mut PgConnection,
    bot_id: &str,
    thread_id: &str,
) -> SnapshotResult<Option<RunRow>> {
    let mut statuses: Vec<&str> = ACTIVE_STATUSES.to_vec();
    statuses.push("failed");
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{RUN_SELECT} WHERE r.\"botId\" = $1 AND r.\"threadId\" = $2
           AND r.trigger <> ALL($3) AND r.status = ANY($4)
           ORDER BY r.\"createdAt\" DESC, r.id DESC LIMIT 1"
    )))
    .bind(bot_id)
    .bind(thread_id)
    .bind(rakazo_core::runs::run_state::BACKGROUND_RUN_TRIGGERS)
    .bind(&statuses)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(row_to_run).transpose()
}

/// The newest terminal run's id, superseding a failure
/// that is no longer the latest terminal (B3).
pub async fn bot_newest_terminal_id(
    conn: &mut PgConnection,
    bot_id: &str,
    thread_id: &str,
) -> SnapshotResult<Option<String>> {
    let id: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM runs
           WHERE "botId" = $1 AND "threadId" = $2
             AND trigger <> ALL($3) AND status = ANY($4)
           ORDER BY "createdAt" DESC, id DESC LIMIT 1"#,
    )
    .bind(bot_id)
    .bind(thread_id)
    .bind(rakazo_core::runs::run_state::BACKGROUND_RUN_TRIGGERS)
    .bind(TERMINAL_STATUSES)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(id)
}

/// A group conversation's active runs (B4): every member
/// bot's runs in the thread plus waiting helpers started
/// from it, ticket and peer runs hidden unless waiting.
pub async fn group_active_runs(
    conn: &mut PgConnection,
    thread_id: &str,
) -> SnapshotResult<Vec<RunRow>> {
    let hidden: Vec<&str> = std::iter::once("bot_message")
        .chain(rakazo_core::runs::run_state::BACKGROUND_RUN_TRIGGERS.iter().copied())
        .collect();
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{RUN_SELECT} WHERE r.status = ANY($2)
           AND (r.trigger <> ALL($3) OR r.status IN ('waiting_input', 'waiting_takeover'))
           AND (r.\"threadId\" = $1 OR (r.trigger = $4 AND r.status = 'waiting_input'
                AND EXISTS (SELECT 1 FROM messages m
                            WHERE m.id = r.\"sourceMessageId\" AND m.\"threadId\" = $1)))
           ORDER BY r.\"createdAt\" DESC"
    )))
    .bind(thread_id)
    .bind(ACTIVE_STATUSES)
    .bind(&hidden)
    .bind(rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(row_to_run).collect()
}

/// The group's recent terminals, newest update first (B4).
pub async fn group_recent_terminals(
    conn: &mut PgConnection,
    thread_id: &str,
) -> SnapshotResult<Vec<RunRow>> {
    let hidden: Vec<&str> = std::iter::once("bot_message")
        .chain(rakazo_core::runs::run_state::BACKGROUND_RUN_TRIGGERS.iter().copied())
        .collect();
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{RUN_SELECT} WHERE r.\"threadId\" = $1
           AND r.trigger <> ALL($2) AND r.status = ANY($3)
           ORDER BY r.\"updatedAt\" DESC, r.id DESC LIMIT 50"
    )))
    .bind(thread_id)
    .bind(&hidden)
    .bind(TERMINAL_STATUSES)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(row_to_run).collect()
}

/// Group headline pick: a waiting ask first, else the
/// newest active run (B4).
pub fn pick_primary_active(runs: &[RunRow]) -> Option<&RunRow> {
    runs.iter()
        .find(|run| run.status == "waiting_input" || run.status == "waiting_takeover")
        .or_else(|| runs.first())
}

/// Bot chat pick: takeover, then running, then leased,
/// then the newest active run (B3).
pub fn pick_primary_private_active(runs: &[RunRow]) -> Option<&RunRow> {
    for wanted in ["waiting_takeover", "running", "leased"] {
        if let Some(run) = runs.iter().find(|run| run.status == wanted) {
            return Some(run);
        }
    }
    runs.first()
}

/// The latest terminal by completion time, then creation,
/// then id (B4).
pub fn pick_latest_terminal(runs: &[RunRow]) -> Option<&RunRow> {
    let end_of = |run: &RunRow| run.completed_at.unwrap_or(run.created_at);
    runs.iter().reduce(|best, run| {
        let (best_end, run_end) = (end_of(best), end_of(run));
        if run_end != best_end {
            return if run_end > best_end { run } else { best };
        }
        if run.created_at != best.created_at {
            return if run.created_at > best.created_at { run } else { best };
        }
        if run.id > best.id { run } else { best }
    })
}

/// Per-bot primary active-run status for group members
/// (B4, TS `botRunStatuses`): idle when none is active.
pub async fn bot_run_statuses(
    conn: &mut PgConnection,
    bot_ids: &[String],
) -> SnapshotResult<HashMap<String, String>> {
    if bot_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let hidden: Vec<&str> = rakazo_core::runs::run_state::BACKGROUND_RUN_TRIGGERS
        .iter()
        .copied()
        .chain(std::iter::once(
            rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER,
        ))
        .collect();
    let rows = sqlx::query(
        r#"SELECT "botId", status FROM runs
           WHERE "botId" = ANY($1) AND status = ANY($2) AND trigger <> ALL($3)
           ORDER BY "createdAt" DESC, id DESC"#,
    )
    .bind(bot_ids)
    .bind(ACTIVE_STATUSES)
    .bind(&hidden)
    .fetch_all(&mut *conn)
    .await?;
    let mut by_bot: HashMap<String, Vec<String>> = HashMap::new();
    for row in &rows {
        by_bot
            .entry(row.try_get("botId")?)
            .or_default()
            .push(row.try_get("status")?);
    }
    let mut out: HashMap<String, String> = HashMap::new();
    for bot_id in bot_ids {
        let statuses = by_bot.get(bot_id).map(Vec::as_slice).unwrap_or(&[]);
        let picked = ["waiting_takeover", "waiting_input", "running", "leased"]
            .iter()
            .find(|wanted| statuses.iter().any(|s| s == *wanted))
            .map(|wanted| wanted.to_string())
            .or_else(|| statuses.first().cloned())
            .unwrap_or_else(|| "idle".to_owned());
        out.insert(bot_id.clone(), picked);
    }
    Ok(out)
}

/// The failure clamp (M2 cut-only path): trim, empty is
/// none, over 300 UTF-16 units cuts to 300 plus "…".
/// MOD-24's provider-error reading has no Rust port yet.
pub fn fail_text(error: Option<&str>) -> Option<String> {
    let trimmed = error?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.encode_utf16().count() <= 300 {
        return Some(trimmed.to_owned());
    }
    let mut units = 0usize;
    let mut cut = String::new();
    for ch in trimmed.chars() {
        let width = ch.len_utf16();
        if units + width > 300 {
            break;
        }
        units += width;
        cut.push(ch);
    }
    cut.push('…');
    Some(cut)
}

/// The error a run answers with (B3): failures clamp,
/// other runs pass their stored error through.
pub fn run_error(run: &RunRow) -> Option<String> {
    if run.status == "failed" {
        fail_text(run.error.as_deref())
    } else {
        run.error.clone()
    }
}

/// Open one stored JSON column the snapshot reads, with
/// the same skip/error split as the event stream.
async fn open_stored_json(
    conn: &mut PgConnection,
    ring: Option<&rakazo_auth::content_rows::ContentKeyRing>,
    space_id: &str,
    location: &rakazo_auth::content_crypto::ContentLocation,
    value: serde_json::Value,
) -> SnapshotResult<Option<serde_json::Value>> {
    let owner = location.owner.clone();
    match open_json(
        ContentSource::Transaction(&mut *conn),
        ring,
        space_id,
        location,
        value,
    )
    .await
    {
        Ok(opened) => Ok(Some(opened)),
        Err(ContentReadError::Unreadable) => {
            tracing::warn!(thread_id = %owner, "stored json unreadable; skipped");
            Ok(None)
        }
        Err(ContentReadError::Storage) => Err(SnapshotError::Database(
            sqlx::Error::Configuration("stored content key lookup failed".into()),
        )),
        Err(ContentReadError::MissingKeyRing) => Err(SnapshotError::Message(
            "content key ring is not configured".to_owned(),
        )),
    }
}

/// The live events of a snapshot (B2): the live types on
/// the given runs, oldest first, payloads opened. An
/// unreadable payload skips its event.
pub async fn live_events(
    conn: &mut PgConnection,
    space_id: &str,
    thread_id: &str,
    run_ids: &[String],
) -> SnapshotResult<Vec<rakazo_core::messages::live::LiveEvent>> {
    if run_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"SELECT id, seq, type, payload, "runId", "botId", "createdAt"
           FROM events
           WHERE "threadId" = $1 AND "runId" = ANY($2) AND type = ANY($3)
           ORDER BY seq ASC"#,
    )
    .bind(thread_id)
    .bind(run_ids)
    .bind(LIVE_EVENT_TYPES)
    .fetch_all(&mut *conn)
    .await?;
    let ring = send_keyring();
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: String = row.try_get("id")?;
        let payload: serde_json::Value = row.try_get("payload")?;
        let location = rakazo_auth::content_crypto::ContentLocation {
            table: "events".to_owned(),
            column: "payload".to_owned(),
            row_id: id.clone(),
            owner: thread_id.to_owned(),
        };
        let Some(payload) = open_stored_json(conn, ring.as_deref(), space_id, &location, payload)
        .await?
        else {
            continue;
        };
        let created: NaiveDateTime = row.try_get("createdAt")?;
        let seq32: i32 = row.try_get("seq")?;
        out.push(rakazo_core::messages::live::LiveEvent {
            id,
            thread_id: thread_id.to_owned(),
            seq: i64::from(seq32),
            ty: row.try_get("type")?,
            payload,
            run_id: row.try_get("runId")?,
            bot_id: row.try_get("botId")?,
            created_at: created.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        });
    }
    Ok(out)
}

/// Whether the run's newest failure event says retryable
/// (B3, TS `hasRetryableFailure`).
async fn has_retryable_failure(
    conn: &mut PgConnection,
    space_id: &str,
    run: &RunRow,
) -> SnapshotResult<bool> {
    let row = sqlx::query(
        r#"SELECT id, payload FROM events
           WHERE "threadId" = $1 AND "runId" = $2 AND type = 'run.failed'
           ORDER BY seq DESC LIMIT 1"#,
    )
    .bind(&run.thread_id)
    .bind(&run.id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let id: String = row.try_get("id")?;
    let payload: serde_json::Value = row.try_get("payload")?;
    let location = rakazo_auth::content_crypto::ContentLocation {
        table: "events".to_owned(),
        column: "payload".to_owned(),
        row_id: id.clone(),
        owner: run.thread_id.clone(),
    };
    let Some(opened) = open_stored_json(conn, send_keyring().as_deref(), space_id, &location, payload)
    .await?
    else {
        return Ok(false);
    };
    Ok(opened.get("retryable").and_then(serde_json::Value::as_bool) == Some(true))
}

/// The retry question (B3; ORG-15 reuses the returned id):
/// the failed run's source answers when it is still the
/// sender's latest request and the bot is free.
pub async fn find_retryable_reply_source(
    conn: &mut PgConnection,
    space_id: &str,
    run: &RunRow,
    viewer_id: Option<&str>,
) -> SnapshotResult<Option<String>> {
    let Some(source_message_id) = run.source_message_id.as_deref() else {
        return Ok(None);
    };
    if run.user_id != viewer_id.unwrap_or_default()
        || !rakazo_core::runs::run_state::can_retry_run(
            Some(&rakazo_core::runs::run_state::RetryableRun {
                status: &run.status,
                trigger: Some(&run.trigger),
                user_id: Some(&run.user_id),
                retryable: has_retryable_failure(conn, space_id, run).await?,
            }),
            viewer_id,
        )
    {
        return Ok(None);
    }
    let source = sqlx::query(
        r#"SELECT seq FROM messages
           WHERE id = $1 AND "threadId" = $2 AND role = 'user' AND "authorUserId" = $3"#,
    )
    .bind(source_message_id)
    .bind(&run.thread_id)
    .bind(run.user_id.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(source) = source else {
        return Ok(None);
    };
    let source_seq: i32 = source.try_get("seq")?;
    let newer: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM messages
           WHERE "threadId" = $1 AND role = 'user' AND seq > $2
             AND NOT ("runId" IS NULL AND "authorUserId" IS NULL
                      AND blocks @> '[{"kind":"bot_message_received"}]'::jsonb)
           LIMIT 1"#,
    )
    .bind(&run.thread_id)
    .bind(source_seq)
    .fetch_optional(&mut *conn)
    .await?;
    if newer.is_some() {
        return Ok(None);
    }
    let busy: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM runs
           WHERE "threadId" = $1 AND "botId" = $2 AND status = ANY($3) LIMIT 1"#,
    )
    .bind(&run.thread_id)
    .bind(&run.bot_id)
    .bind(ACTIVE_STATUSES)
    .fetch_optional(&mut *conn)
    .await?;
    if busy.is_some() {
        return Ok(None);
    }
    Ok(Some(source_message_id.to_owned()))
}

/// The bot row a bot snapshot reads its computer from.
#[derive(Clone, Debug)]
pub struct BotSnapRow {
    pub id: String,
    pub name: String,
    pub conversation_mode: String,
    pub computer_id: Option<String>,
    pub space_id: String,
}

/// The bot in this space (resolve already admitted it).
pub async fn bot_row(
    conn: &mut PgConnection,
    space_id: &str,
    bot_id: &str,
) -> SnapshotResult<Option<BotSnapRow>> {
    let row = sqlx::query(
        r#"SELECT id, name, "conversationMode", "computerId", "spaceId"
           FROM bots WHERE id = $1 AND "spaceId" = $2"#,
    )
    .bind(bot_id)
    .bind(space_id)
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        Some(row) => Ok(Some(BotSnapRow {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            conversation_mode: row.try_get("conversationMode")?,
            computer_id: row.try_get("computerId")?,
            space_id: row.try_get("spaceId")?,
        })),
        None => Ok(None),
    }
}

/// One active group member for a group snapshot (B4):
/// archived bots are not members here.
#[derive(Clone, Debug)]
pub struct GroupSnapMember {
    pub bot_id: String,
    pub name: String,
    pub color: String,
    pub avatar_set: Option<String>,
}

/// The group a group snapshot reads (B4): live members in
/// member order, archived only when allowed. No minimum
/// member count — that is `groups/get`'s rule, not this one.
pub struct GroupSnapRow {
    pub name: String,
    pub members: Vec<GroupSnapMember>,
}

pub async fn group_snapshot_row(
    conn: &mut PgConnection,
    space_id: &str,
    group_id: &str,
    include_archived: bool,
) -> SnapshotResult<Option<GroupSnapRow>> {
    let group = sqlx::query(
        r#"SELECT name, "archivedAt" FROM chat_groups
           WHERE id = $1 AND "spaceId" = $2"#,
    )
    .bind(group_id)
    .bind(space_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(group) = group else {
        return Ok(None);
    };
    let archived_at: Option<NaiveDateTime> = group.try_get("archivedAt")?;
    if archived_at.is_some() && !include_archived {
        return Ok(None);
    }
    let rows = sqlx::query(
        r#"SELECT b.id, b.name, b.color, b."avatarSet"
           FROM chat_group_members m
           JOIN bots b ON b.id = m."botId"
           WHERE m."groupId" = $1 AND b."archivedAt" IS NULL
           ORDER BY m."createdAt" ASC, m."botId" ASC"#,
    )
    .bind(group_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut members = Vec::with_capacity(rows.len());
    for row in &rows {
        let raw_avatar: Option<String> = row.try_get("avatarSet")?;
        let avatar = match rakazo_contracts::bots_avatar::resolve_bot_avatar_set(
            raw_avatar.as_deref(),
        ) {
            rakazo_contracts::bots_avatar::BotAvatarSet::Organic => "organic",
            rakazo_contracts::bots_avatar::BotAvatarSet::Rakazo => "rakazo",
        };
        members.push(GroupSnapMember {
            bot_id: row.try_get("id")?,
            name: row.try_get("name")?,
            color: row.try_get("color")?,
            avatar_set: Some(avatar.to_owned()),
        });
    }
    Ok(Some(GroupSnapRow {
        name: group.try_get("name")?,
        members,
    }))
}

struct KindCapabilities {
    in_place_update: bool,
    terminal: bool,
    runs_on_user_machine: bool,
}

/// The kind table the shipped computer status reads (TS
/// provider capabilities reduced to what it ported).
fn kind_capabilities(kind: &str) -> KindCapabilities {
    if kind == "desktop" {
        KindCapabilities {
            in_place_update: false,
            terminal: false,
            runs_on_user_machine: true,
        }
    } else {
        KindCapabilities {
            in_place_update: true,
            terminal: true,
            runs_on_user_machine: false,
        }
    }
}

const DISK_WARNING_PERCENT: i64 = 90;

/// The viewed computer's status (B5): the bot's linked
/// computer (or the viewer's member computer for a
/// private bot), its lease-based work, and the shared
/// flag — TS `toComputerStatus` over `resolveComputerWork`.
pub async fn bot_computer_status(
    conn: &mut PgConnection,
    viewer_id: &str,
    bot: &BotSnapRow,
) -> SnapshotResult<rakazo_contracts::computers::ComputerStatus> {
    use rakazo_contracts::computers::{
        ComputerControlHolder, ComputerStatus, ComputerStatusState,
    };
    use rakazo_contracts::ids::{ComputerMode, Id, SandboxKind};

    let private_bot = bot.conversation_mode == "private";
    let computer_row = if private_bot {
        let scope_key = format!("member:{}:{}", bot.id, viewer_id);
        sqlx::query(
            r#"SELECT id, kind, state, "providerRef", "controlHolder", "controlBotId",
                      "controlUserId", "controlLeaseId", "controlLeaseExpiresAt",
                      "homeRevision", "diskUsedBytes", "diskFreeBytes", "diskDismissedPercent",
                      scope, "scopeKey"
               FROM computers WHERE "scopeKey" = $1"#,
        )
        .bind(&scope_key)
        .fetch_optional(&mut *conn)
        .await?
    } else {
        match &bot.computer_id {
            Some(computer_id) => {
                sqlx::query(
                    r#"SELECT id, kind, state, "providerRef", "controlHolder", "controlBotId",
                              "controlUserId", "controlLeaseId", "controlLeaseExpiresAt",
                              "homeRevision", "diskUsedBytes", "diskFreeBytes", "diskDismissedPercent",
                              scope, "scopeKey"
                       FROM computers WHERE id = $1"#,
                )
                .bind(computer_id)
                .fetch_optional(&mut *conn)
                .await?
            }
            None => None,
        }
    };

    let bot_id = Id::new(bot.id.clone()).map_err(|_| {
        SnapshotError::Message("stored bot identifier is invalid".to_owned())
    })?;
    let Some(row) = computer_row else {
        return Ok(ComputerStatus {
            bot_id,
            computer_id: None,
            mode: ComputerMode::Team,
            kind: SandboxKind::new("fake").unwrap_or_else(|_| SandboxKind::new("docker").expect("docker kind")),
            state: ComputerStatusState::Stopped,
            control_holder: ComputerControlHolder::None,
            control_bot_id: None,
            takeover_requested: false,
            screen_available: false,
            screen_width: 1280,
            screen_height: 720,
            home_revision: None,
            busy_bot_name: None,
            can_update: false,
            terminal_available: false,
            runs_on_user_machine: None,
            disk_full_percent: None,
            shared: None,
            controlled_by_other: None,
            repair_blocked: None,
            control_lease_id: None,
        });
    };

    let computer_id_text: String = row.try_get("id")?;
    let kind_text: String = row.try_get("kind")?;
    let raw_state: String = row.try_get("state")?;
    let scope: String = row.try_get("scope")?;
    let capabilities = kind_capabilities(&kind_text);
    let now = Utc::now().naive_utc();

    // Work (TS resolveComputerWork): the bot's lease on
    // this computer, its run, and any takeover waiting.
    let lease = sqlx::query(
        r#"SELECT "runId", "expiresAt" FROM computer_execution_leases
           WHERE "computerId" = $1 AND "botId" = $2"#,
    )
    .bind(&computer_id_text)
    .bind(&bot.id)
    .fetch_optional(&mut *conn)
    .await?;
    let lease_run_id: Option<String> = match &lease {
        Some(row) => row.try_get("runId")?,
        None => None,
    };
    let lease_expires: Option<NaiveDateTime> = match &lease {
        Some(row) => row.try_get("expiresAt")?,
        None => None,
    };
    let run_status: Option<String> = match &lease_run_id {
        Some(run_id) => {
            sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
                .bind(run_id)
                .fetch_optional(&mut *conn)
                .await?
        }
        None => None,
    };
    let lease_active = lease_expires.is_some_and(|expires| expires > now);
    let holder_live = {
        let control_expires: Option<NaiveDateTime> = row.try_get("controlLeaseExpiresAt")?;
        control_expires.is_some_and(|expires| expires > now)
            || (control_expires.is_none()
                && row.try_get::<Option<String>, _>("controlLeaseId")?.is_some())
    };
    let run_active = run_status
        .as_deref()
        .is_some_and(|status| ACTIVE_STATUSES.contains(&status));
    let working = run_status.as_deref() != Some("waiting_takeover")
        && (run_active || (lease_active && lease_run_id.is_some() && run_status.is_none()));
    let busy_bot_name = working.then(|| bot.name.clone());

    let member_scope = scope == "member";
    let member_bot_id: Option<String> = if member_scope {
        sqlx::query_scalar(r#"SELECT "memberBotId" FROM computers WHERE id = $1"#)
            .bind(&computer_id_text)
            .fetch_one(&mut *conn)
            .await?
    } else {
        None
    };
    let computer_user_id: String = sqlx::query_scalar(
        r#"SELECT "userId" FROM computers WHERE id = $1"#,
    )
    .bind(&computer_id_text)
    .fetch_one(&mut *conn)
    .await?;
    let waiting: Option<(String, String)> = if member_scope {
        if member_bot_id.is_none() {
            None
        } else {
            sqlx::query(
                r#"SELECT r.id, r."userId" FROM runs r
                   LEFT JOIN threads t ON t.id = r."threadId"
                   WHERE r."botId" = $2 AND r.status = 'waiting_takeover'
                     AND (t."memberUserId" = $3
                          OR EXISTS (SELECT 1 FROM messages m
                                     JOIN threads mt ON mt.id = m."threadId"
                                     WHERE m.id = r."sourceMessageId"
                                       AND mt."memberUserId" = $3))
                   ORDER BY r."createdAt" ASC LIMIT 1"#,
            )
            .bind(&computer_id_text)
            .bind(member_bot_id.as_deref().unwrap_or_default())
            .bind(&computer_user_id)
            .fetch_optional(&mut *conn)
            .await?
            .map(|row| {
                Ok::<(String, String), SnapshotError>((
                    row.try_get("id")?,
                    row.try_get("userId")?,
                ))
            })
            .transpose()?
        }
    } else {
        sqlx::query(
            r#"SELECT r.id, r."userId" FROM runs r
               LEFT JOIN bots b ON b.id = r."botId"
               LEFT JOIN threads t ON t.id = r."threadId"
               WHERE b."computerId" = $1 AND r.status = 'waiting_takeover'
                 AND t."memberUserId" IS NULL
               ORDER BY r."createdAt" ASC LIMIT 1"#,
        )
        .bind(&computer_id_text)
        .fetch_optional(&mut *conn)
        .await?
        .map(|row| {
            Ok::<(String, String), SnapshotError>((row.try_get("id")?, row.try_get("userId")?))
        })
        .transpose()?
    };
    let takeover_user = waiting.as_ref().map(|(_, user)| user.clone());
    let takeover_flag = waiting.is_some()
        && (takeover_user.as_deref() == Some(viewer_id));

    let control_holder_text: Option<String> = row.try_get("controlHolder")?;
    let holder = match control_holder_text.as_deref() {
        Some("user") => ComputerControlHolder::User,
        Some("bot") => ComputerControlHolder::Bot,
        _ => ComputerControlHolder::None,
    };
    let control_bot_id: Option<String> = row.try_get("controlBotId")?;
    let control_user_id: Option<String> = row.try_get("controlUserId")?;
    let holds =
        holder_live && control_user_id.as_deref() == Some(viewer_id) && control_bot_id.as_deref() == Some(bot.id.as_str());
    let shared = if private_bot {
        false
    } else {
        let count: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM space_members WHERE "spaceId" = $1"#,
        )
        .bind(&bot.space_id)
        .fetch_one(&mut *conn)
        .await?;
        count > 1
    };
    let disk_percent: Option<i64> = {
        let used: Option<i64> = row.try_get("diskUsedBytes")?;
        let free: Option<i64> = row.try_get("diskFreeBytes")?;
        match (used, free) {
            (Some(used), Some(free)) if used + free > 0 => {
                Some(used * 100 / (used + free))
            }
            _ => None,
        }
    };
    let disk_full = disk_percent.is_some_and(|percent| {
        let dismissed: Option<i64> = row.try_get("diskDismissedPercent").unwrap_or(None);
        percent >= DISK_WARNING_PERCENT && Some(percent) != dismissed
    });
    let state = match raw_state.as_str() {
        "quarantined" => ComputerStatusState::Error,
        "suspending" => ComputerStatusState::Running,
        "stopped" => ComputerStatusState::Stopped,
        "booting" => ComputerStatusState::Booting,
        "running" => ComputerStatusState::Running,
        "suspended" => ComputerStatusState::Suspended,
        "error" => ComputerStatusState::Error,
        _ => ComputerStatusState::Stopped,
    };
    let screen_available = matches!(raw_state.as_str(), "running" | "booting");
    let own_lease_id = if holder == ComputerControlHolder::User
        && control_bot_id.as_deref() == Some(bot.id.as_str())
        && holds
    {
        row.try_get::<Option<String>, _>("controlLeaseId")?
            .and_then(|id| Id::new(id).ok())
    } else {
        None
    };
    Ok(ComputerStatus {
        bot_id,
        computer_id: Id::new(computer_id_text).ok(),
        mode: if scope == "team" {
            ComputerMode::Team
        } else {
            ComputerMode::Dedicated
        },
        kind: SandboxKind::new(&kind_text).unwrap_or_else(|_| SandboxKind::new("docker").expect("docker kind")),
        state,
        control_holder: holder,
        control_bot_id: control_bot_id.and_then(|id| Id::new(id).ok()),
        takeover_requested: takeover_flag,
        screen_available,
        screen_width: 1280,
        screen_height: 720,
        home_revision: row.try_get("homeRevision")?,
        busy_bot_name,
        can_update: capabilities.in_place_update,
        terminal_available: capabilities.terminal,
        runs_on_user_machine: capabilities.runs_on_user_machine.then_some(true),
        disk_full_percent: disk_full.then_some(disk_percent.unwrap_or_default()),
        shared: shared.then_some(true),
        controlled_by_other: (holder == ComputerControlHolder::User && !holds).then_some(true),
        repair_blocked: (capabilities.in_place_update && raw_state == "suspending").then_some(true),
        control_lease_id: own_lease_id,
    })
}
