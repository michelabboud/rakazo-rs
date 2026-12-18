//! Cloud-agent rows (TOOL-24): the persisted
//! intent one launch writes before any provider
//! call, read back by the poll job under its row
//! lease. TS source:
//! `packages/adapters/src/cloud-agents/cloud-agent-service.ts`
//! and `cloud-agent-poll.ts` over the `cloud_agents`
//! table. Every write the poll makes is fenced by
//! `(id, version)` and checked against the lease in
//! the caller's transaction.

use std::sync::Arc;

use chrono::NaiveDateTime;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row};

use rakazo_auth::content_rows::ContentKeyRing;

use crate::error::Result;
use crate::run_history::{open_blocks, seal_blocks};

/// One `cloud_agents` row.
#[derive(Clone, Debug)]
pub struct CloudAgentRow {
    pub id: String,
    pub operation_key: String,
    pub provider_key: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub thread_id: String,
    pub message_id: Option<String>,
    pub remote_id: Option<String>,
    pub latest_run_id: Option<String>,
    pub title: String,
    pub status: String,
    pub url: String,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
    pub launch_request: Value,
    pub launch_dispatched: bool,
    pub followup: Option<Value>,
    pub followup_dispatched_at: Option<NaiveDateTime>,
    pub cancel_requested: bool,
    pub generation: i32,
    pub wake_generation: i32,
    pub version: i32,
    pub next_poll_at: Option<NaiveDateTime>,
    pub error_count: i32,
}

fn from_row(row: &sqlx::postgres::PgRow) -> Result<CloudAgentRow> {
    Ok(CloudAgentRow {
        id: row.try_get("id")?,
        operation_key: row.try_get("operationKey")?,
        provider_key: row.try_get("providerKey")?,
        space_id: row.try_get("spaceId")?,
        user_id: row.try_get("userId")?,
        bot_id: row.try_get("botId")?,
        thread_id: row.try_get("threadId")?,
        message_id: row.try_get("messageId")?,
        remote_id: row.try_get("remoteId")?,
        latest_run_id: row.try_get("latestRunId")?,
        title: row.try_get("title")?,
        status: row.try_get("status")?,
        url: row.try_get("url")?,
        branch: row.try_get("branch")?,
        pr_url: row.try_get("prUrl")?,
        launch_request: row.try_get("launchRequest")?,
        launch_dispatched: row.try_get("launchDispatched")?,
        followup: row.try_get("followup")?,
        followup_dispatched_at: row.try_get("followupDispatchedAt")?,
        cancel_requested: row.try_get("cancelRequested")?,
        generation: row.try_get("generation")?,
        wake_generation: row.try_get("wakeGeneration")?,
        version: row.try_get("version")?,
        next_poll_at: row.try_get("nextPollAt")?,
        error_count: row.try_get("errorCount")?,
    })
}

/// The card block for a row (TS
/// `cloudAgentBlockFromPayload` over the row): only
/// https urls without userinfo survive, and an
/// unknown status reads as running.
pub fn block_json(row: &CloudAgentRow) -> Value {
    let mut block = json!({
        "kind": "cloud_agent",
        "agentId": row.id,
        "title": row.title,
        "status": match row.status.as_str() {
            "finished" | "failed" | "cancelled" | "expired" => row.status.clone(),
            _ => "running".to_owned(),
        },
        "url": rakazo_adapters::cloud_agents::cloud_agent_https_url(&row.url)
            .unwrap_or_default(),
    });
    if let Some(branch) = &row.branch
        && !branch.is_empty()
    {
        block["branch"] = json!(branch);
    }
    if let Some(pr_url) = &row.pr_url
        && let Some(url) = rakazo_adapters::cloud_agents::cloud_agent_https_url(pr_url)
    {
        block["prUrl"] = json!(url);
    }
    if let Some(run_id) = &row.latest_run_id
        && !run_id.is_empty()
    {
        block["latestRunId"] = json!(run_id);
    }
    block
}

/// What a launch inserts.
#[derive(Clone, Debug)]
pub struct NewCloudAgent<'a> {
    pub operation_key: &'a str,
    pub provider_key: &'a str,
    pub space_id: &'a str,
    pub user_id: &'a str,
    pub bot_id: &'a str,
    pub thread_id: &'a str,
    pub title: &'a str,
    pub launch_request: &'a Value,
}

/// Insert the launch intent and return its row.
pub async fn insert(
    conn: &mut PgConnection,
    agent: &NewCloudAgent<'_>,
) -> Result<CloudAgentRow> {
    let id = crate::chat_blocks::new_id("cloud_agent");
    let row = sqlx::query(
        r#"INSERT INTO cloud_agents
             (id, "operationKey", "providerKey", "spaceId", "userId", "botId",
              "threadId", title, "launchRequest", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, clock_timestamp())
           RETURNING id, "operationKey", "providerKey", "spaceId", "userId", "botId",
    "threadId", "messageId", "remoteId", "latestRunId", title, status, url, branch,
    "prUrl", "launchRequest", "launchDispatched", followup, "followupDispatchedAt",
    "cancelRequested", generation, "wakeGeneration", version, "nextPollAt", "errorCount""#,
    )
    .bind(&id)
    .bind(agent.operation_key)
    .bind(agent.provider_key)
    .bind(agent.space_id)
    .bind(agent.user_id)
    .bind(agent.bot_id)
    .bind(agent.thread_id)
    .bind(agent.title)
    .bind(agent.launch_request)
    .fetch_one(&mut *conn)
    .await?;
    from_row(&row)
}

pub async fn find_by_id(conn: &mut PgConnection, id: &str) -> Result<Option<CloudAgentRow>> {
    let row = sqlx::query(
        r#"SELECT id, "operationKey", "providerKey", "spaceId", "userId", "botId",
    "threadId", "messageId", "remoteId", "latestRunId", title, status, url, branch,
    "prUrl", "launchRequest", "launchDispatched", followup, "followupDispatchedAt",
    "cancelRequested", generation, "wakeGeneration", version, "nextPollAt", "errorCount" FROM cloud_agents WHERE id = $1"#,
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn find_by_operation_key(
    conn: &mut PgConnection,
    operation_key: &str,
) -> Result<Option<CloudAgentRow>> {
    let row = sqlx::query(
        r#"SELECT id, "operationKey", "providerKey", "spaceId", "userId", "botId",
    "threadId", "messageId", "remoteId", "latestRunId", title, status, url, branch,
    "prUrl", "launchRequest", "launchDispatched", followup, "followupDispatchedAt",
    "cancelRequested", generation, "wakeGeneration", version, "nextPollAt", "errorCount" FROM cloud_agents WHERE "operationKey" = $1"#,
    )
    .bind(operation_key)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(from_row).transpose()
}

/// The agent an actor may act on (T24-12): its id,
/// in their space, theirs, on a usable connection
/// key — the deployment's key(s), or a person's own
/// environment key (`mcp:`) where those count.
pub async fn find_owned(
    conn: &mut PgConnection,
    id: &str,
    space_id: &str,
    user_id: &str,
    keys: &[String],
    include_user_prefix: bool,
) -> Result<Option<CloudAgentRow>> {
    if keys.is_empty() && !include_user_prefix {
        return Ok(None);
    }
    let row = sqlx::query(
        r#"SELECT id, "operationKey", "providerKey", "spaceId", "userId", "botId",
    "threadId", "messageId", "remoteId", "latestRunId", title, status, url, branch,
    "prUrl", "launchRequest", "launchDispatched", followup, "followupDispatchedAt",
    "cancelRequested", generation, "wakeGeneration", version, "nextPollAt", "errorCount" FROM cloud_agents
            WHERE id = $1 AND "spaceId" = $2 AND "userId" = $3
              AND ("providerKey" = ANY($4::text[]) OR ($5 AND "providerKey" LIKE 'mcp:%'))"#,
    )
    .bind(id)
    .bind(space_id)
    .bind(user_id)
    .bind(keys)
    .bind(include_user_prefix)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(from_row).transpose()
}

/// Name the card message on the row after the
/// launch message lands (TS `messageId` update).
pub async fn set_message_id(
    conn: &mut PgConnection,
    id: &str,
    message_id: &str,
) -> Result<CloudAgentRow> {
    let row = sqlx::query(
        r#"UPDATE cloud_agents SET "messageId" = $2 WHERE id = $1
           RETURNING id, "operationKey", "providerKey", "spaceId", "userId", "botId",
    "threadId", "messageId", "remoteId", "latestRunId", title, status, url, branch,
    "prUrl", "launchRequest", "launchDispatched", followup, "followupDispatchedAt",
    "cancelRequested", generation, "wakeGeneration", version, "nextPollAt", "errorCount""#,
    )
    .bind(id)
    .bind(message_id)
    .fetch_one(&mut *conn)
    .await?;
    from_row(&row)
}

/// Cancel requested (T24-14): unconditional, bumps
/// the version so a poll in flight stands down.
pub async fn request_cancel(conn: &mut PgConnection, id: &str) -> Result<()> {
    sqlx::query(
        r#"UPDATE cloud_agents
            SET "cancelRequested" = true, version = version + 1,
                "nextPollAt" = clock_timestamp()
            WHERE id = $1"#,
    )
    .bind(id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// One fenced write (TS `updateMany` where
/// `{id, version}`): `None` fields stay unchanged,
/// the `Option<Option<..>>` fields set or clear.
/// Returns the rows changed (0 or 1).
#[derive(Clone, Debug, Default)]
pub struct CloudAgentUpdate {
    pub title: Option<String>,
    pub status: Option<String>,
    pub url: Option<String>,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
    pub latest_run_id: Option<String>,
    pub remote_id: Option<String>,
    pub launch_request: Option<Value>,
    pub launch_dispatched: Option<bool>,
    /// Outer `None` keeps it; inner `None` clears it.
    pub followup: Option<Option<Value>>,
    pub followup_dispatched_at: Option<Option<NaiveDateTime>>,
    pub cancel_requested: Option<bool>,
    pub next_poll_at: Option<Option<NaiveDateTime>>,
    pub error_count_set: Option<i32>,
    pub error_count_inc: bool,
    pub generation_inc: bool,
    pub version_inc: bool,
    pub wake_generation: Option<i32>,
}

pub async fn update_fenced(
    conn: &mut PgConnection,
    id: &str,
    version: i32,
    update: &CloudAgentUpdate,
) -> Result<u64> {
    let mut builder = QueryBuilder::<Postgres>::new(
        r#"UPDATE cloud_agents SET "#,
    );
    let mut first = true;
    let mut push = |builder: &mut QueryBuilder<Postgres>, fragment: &str| {
        if !first {
            builder.push(", ");
        }
        first = false;
        builder.push(fragment);
    };
    if let Some(title) = &update.title {
        push(&mut builder, r#""title""#);
        builder.push(" = ");
        builder.push_bind(title.clone());
    }
    if let Some(status) = &update.status {
        push(&mut builder, r#"status"#);
        builder.push(" = ");
        builder.push_bind(status.clone());
    }
    if let Some(url) = &update.url {
        push(&mut builder, r#"url"#);
        builder.push(" = ");
        builder.push_bind(url.clone());
    }
    if let Some(branch) = &update.branch {
        push(&mut builder, r#"branch"#);
        builder.push(" = ");
        builder.push_bind(branch.clone());
    }
    if let Some(pr_url) = &update.pr_url {
        push(&mut builder, r#""prUrl""#);
        builder.push(" = ");
        builder.push_bind(pr_url.clone());
    }
    if let Some(run_id) = &update.latest_run_id {
        push(&mut builder, r#""latestRunId""#);
        builder.push(" = ");
        builder.push_bind(run_id.clone());
    }
    if let Some(remote_id) = &update.remote_id {
        push(&mut builder, r#""remoteId""#);
        builder.push(" = ");
        builder.push_bind(remote_id.clone());
    }
    if let Some(request) = &update.launch_request {
        push(&mut builder, r#""launchRequest""#);
        builder.push(" = ");
        builder.push_bind(request.clone());
    }
    if let Some(dispatched) = update.launch_dispatched {
        push(&mut builder, r#""launchDispatched""#);
        builder.push(" = ");
        builder.push_bind(dispatched);
    }
    if let Some(followup) = &update.followup {
        push(&mut builder, r#"followup"#);
        builder.push(" = ");
        builder.push_bind(followup.clone());
    }
    if let Some(at) = update.followup_dispatched_at {
        push(&mut builder, r#""followupDispatchedAt""#);
        builder.push(" = ");
        builder.push_bind(at);
    }
    if let Some(cancel) = update.cancel_requested {
        push(&mut builder, r#""cancelRequested""#);
        builder.push(" = ");
        builder.push_bind(cancel);
    }
    if let Some(at) = update.next_poll_at {
        push(&mut builder, r#""nextPollAt""#);
        builder.push(" = ");
        builder.push_bind(at);
    }
    if let Some(count) = update.error_count_set {
        push(&mut builder, r#""errorCount""#);
        builder.push(" = ");
        builder.push_bind(count);
    } else if update.error_count_inc {
        push(&mut builder, r#""errorCount" = "errorCount" + 1"#);
    }
    if update.generation_inc {
        push(&mut builder, r#"generation = generation + 1"#);
    }
    if update.version_inc {
        push(&mut builder, r#"version = version + 1"#);
    }
    if let Some(wake) = update.wake_generation {
        push(&mut builder, r#""wakeGeneration""#);
        builder.push(" = ");
        builder.push_bind(wake);
    }
    builder.push(" WHERE id = ");
    builder.push_bind(id.to_owned());
    builder.push(" AND version = ");
    builder.push_bind(version);
    let result = builder.build().execute(&mut *conn).await?;
    Ok(result.rows_affected())
}

/// Rows whose poll is due on a usable key (T24-29):
/// the deployment's key in its space, plus a
/// person's own `mcp:` environments.
pub async fn due_poll_ids(
    pool: &PgPool,
    deployment_key: Option<(&str, Option<&str>)>,
    include_user_prefix: bool,
) -> Result<Vec<String>> {
    let (key, space) = match deployment_key {
        Some((key, space)) => (Some(key.to_owned()), space.map(str::to_owned)),
        None => (None, None),
    };
    let rows = sqlx::query(
        r#"SELECT id FROM cloud_agents
            WHERE "nextPollAt" <= clock_timestamp()
              AND (
                ($1::text IS NOT NULL AND "providerKey" = $1
                 AND ($2::text IS NULL OR "spaceId" = $2))
                OR ($3 AND "providerKey" LIKE 'mcp:%')
              )
            ORDER BY "nextPollAt" ASC, id ASC
            LIMIT 100"#,
    )
    .bind(key)
    .bind(space)
    .bind(include_user_prefix)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| row.try_get::<String, _>("id").map_err(Into::into))
        .collect()
}

/// Whether the person still has agents on their
/// own environments in this space (the cleanup
/// offer, T24-3).
pub async fn exists_user_agent(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> Result<bool> {
    let found: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM cloud_agents
            WHERE "spaceId" = $1 AND "userId" = $2 AND "providerKey" LIKE 'mcp:%'
            LIMIT 1"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

/// The card is still there (T24-21 abandonment).
pub async fn card_exists(
    conn: &mut PgConnection,
    message_id: &str,
    thread_id: &str,
) -> Result<bool> {
    let found: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM messages WHERE id = $1 AND "threadId" = $2"#,
    )
    .bind(message_id)
    .bind(thread_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

/// The person is still a member of the space.
pub async fn member_exists(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> Result<bool> {
    let found: Option<String> = sqlx::query_scalar(
        r#"SELECT "spaceId" FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

/// The bot is still there and not archived.
pub async fn bot_active_exists(
    conn: &mut PgConnection,
    bot_id: &str,
    space_id: &str,
) -> Result<bool> {
    let found: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM bots
            WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#,
    )
    .bind(bot_id)
    .bind(space_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

/// Touch the thread row under the finish lock order
/// (thread first, TS `nextEventSeq` increment 0).
/// False when the thread is gone.
pub async fn lock_thread_touch(
    conn: &mut PgConnection,
    thread_id: &str,
    space_id: &str,
) -> Result<bool> {
    let result = sqlx::query(
        r#"UPDATE threads SET "nextEventSeq" = "nextEventSeq"
            WHERE id = $1 AND "spaceId" = $2"#,
    )
    .bind(thread_id)
    .bind(space_id)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// The card message's opened blocks, when the
/// message is still in its thread.
pub async fn read_card_blocks(
    conn: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
) -> Result<Option<Value>> {
    let row = sqlx::query(
        r#"SELECT blocks FROM messages WHERE id = $1 AND "threadId" = $2"#,
    )
    .bind(message_id)
    .bind(thread_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored: Value = row.try_get("blocks")?;
    Ok(Some(open_blocks(ring, space_id, thread_id, message_id, &stored)))
}

/// Write the card message's blocks back, sealed
/// exactly as the launch wrote them.
pub async fn write_card_blocks(
    conn: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    blocks: &Value,
) -> Result<()> {
    let sealed = seal_blocks(ring, space_id, thread_id, message_id, blocks);
    sqlx::query(r#"UPDATE messages SET blocks = $3::jsonb WHERE id = $1 AND "threadId" = $2"#)
        .bind(message_id)
        .bind(thread_id)
        .bind(&sealed)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The wake run creation (T24-27): a queued task
/// with the fixed prompt and its queued run
/// (`cloud_agent` trigger, generation nonce), plus
/// the mirror row. The caller sets
/// `wakeGeneration` in the same transaction.
pub async fn create_wake_run(
    conn: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    row: &CloudAgentRow,
    prompt: &str,
) -> Result<String> {
    let task_id = crate::chat_blocks::new_id("task");
    let sealed_prompt = match ring.and_then(|ring| ring.current_for_space(&row.space_id)) {
        Some(key) => rakazo_auth::content_crypto::seal_text(
            &key,
            &rakazo_auth::content_crypto::ContentLocation {
                table: "tasks".to_owned(),
                column: "prompt".to_owned(),
                row_id: task_id.clone(),
                owner: row.thread_id.clone(),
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
    .bind(&row.space_id)
    .bind(&row.bot_id)
    .bind(&row.thread_id)
    .bind(&row.user_id)
    .bind(&sealed_prompt)
    .execute(&mut *conn)
    .await?;
    let run_id = crate::chat_blocks::new_id("run");
    let nonce = format!("cloud-agent-wake-run:{}:{}", row.id, row.generation);
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
               status, trigger, "clientNonce", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', 'cloud_agent', $7, clock_timestamp(), clock_timestamp())"#,
    )
    .bind(&run_id)
    .bind(&row.space_id)
    .bind(&row.bot_id)
    .bind(&row.thread_id)
    .bind(&task_id)
    .bind(&row.user_id)
    .bind(&nonce)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        r#"INSERT INTO rakazo_runs
             (run_id, bot_id, thread_id, prompt, status, status_history, task_id,
              space_id, user_id, created_at, updated_at, trigger)
           VALUES ($1, $2, $3, $4, 'queued', '["queued"]'::jsonb, $5, $6, $7,
                   clock_timestamp(), clock_timestamp(), 'cloud_agent')"#,
    )
    .bind(&run_id)
    .bind(&row.bot_id)
    .bind(&row.thread_id)
    .bind(prompt)
    .bind(&task_id)
    .bind(&row.space_id)
    .bind(&row.user_id)
    .execute(&mut *conn)
    .await?;
    Ok(run_id)
}

/// Stamp the generation the wake run was created
/// for (TS finishPoll's plain update by id).
pub async fn set_wake_generation(
    conn: &mut PgConnection,
    id: &str,
    generation: i32,
) -> Result<()> {
    sqlx::query(r#"UPDATE cloud_agents SET "wakeGeneration" = $2 WHERE id = $1"#)
        .bind(id)
        .bind(generation)
        .execute(&mut *conn)
        .await?;
    Ok(())
}
