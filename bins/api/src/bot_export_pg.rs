//! One bot's export, and chosen bots as a zip (ACC-18): the
//! manifest builder, `export/bot`, and the two HTTP routes.
//! TS source: apps/api/src/bots/bot-export.ts.
//!
//! Not mounted in production yet: TOOL-40 (HomeStore) is not in
//! main, so per the plan the procedure and routes stay out of the
//! router and allow list (step 3, as ACC-17); tests mount them
//! through `mounted()` with fakes.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{Datelike, NaiveDateTime, Timelike, Utc};
use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::bots_avatar::{BotAvatarSet, resolve_bot_avatar_set};
use rakazo_contracts::ids::{Actor, Id};
use rakazo_contracts::threads::{MessageAuthor, ReplyQuote, message_reply_preview};
use rakazo_contracts::threads_message_blocks::{MessageBlock, MessageRole};
use rakazo_core::bot_export::{
    ARCHIVE_MAX_BYTES, BOT_ID_MAX_LENGTH, BOTS_EXPORT_MAX, EXPORT_MAX_BYTES, MESSAGE_PAGE_SIZE,
    POST_BODY_LIMIT_BYTES, bot_export_paths, call_id_from_client_nonce, entry_overhead,
    export_file, importable_json, utf16_len,
};
use rakazo_core::zip_write::{DosTime, ZipError, ZipLimits, ZipSink, ZipWriter};
use rakazo_db::content_read::{ContentSource, open_json, open_text};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

use crate::account_export_routes::{WorkspaceFiles, WorkspaceLimits};
use crate::auth_routes::AuthStore;
use crate::conversation_scope::{bot_chat_sql, ensure_member_threads, space_member_sql};
use crate::export_links;
use crate::rpc::RpcError;

/// Who the session names, for POST (TS `sessionActor`). The
/// production resolver lands with the mount (TOOL-40).
pub trait SessionActor: Send + Sync {
    fn actor<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> Pin<Box<dyn Future<Output = Option<Actor>> + Send + 'a>>;
}

/// Everything the bot export needs.
pub struct BotExportDeps {
    pub pool: PgPool,
    pub auth: AuthStore,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub workspace: Arc<dyn WorkspaceFiles>,
    pub session_actor: Arc<dyn SessionActor>,
}

#[derive(Debug)]
pub enum BotExportError {
    /// Gone, archived, foreign, or without a chat or computer:
    /// TS `IsolationError` (`Resource not found`).
    NotFound,
    /// A workspace file over the cap refuses the whole bot
    /// (`BotExportTooLargeError`).
    TooLarge,
    Internal(String),
}

impl From<sqlx::Error> for BotExportError {
    fn from(error: sqlx::Error) -> Self {
        BotExportError::Internal(error.to_string())
    }
}

/// A bot as `getBot` resolves it for export (E1): in the actor's
/// space, not archived, with its chat and its computer.
pub struct ExportedBot {
    pub id: String,
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub color: Option<String>,
    pub avatar_set: Option<String>,
    pub conversation_mode: Option<String>,
    pub thread_id: String,
    pub home_key: String,
    pub computer_scope: String,
}

impl ExportedBot {
    fn is_private(&self) -> bool {
        self.conversation_mode.as_deref() == Some("private")
    }
}

/// `parseComputerMode`: team and dedicated stand; member is a
/// dedicated computer; anything else is an unknown scope error.
enum ComputerMode {
    Team,
    Dedicated,
}

fn parse_computer_mode(scope: &str) -> Result<ComputerMode, BotExportError> {
    match scope {
        "team" => Ok(ComputerMode::Team),
        "dedicated" | "member" => Ok(ComputerMode::Dedicated),
        other => Err(BotExportError::Internal(format!(
            "Unknown computer scope: {other}"
        ))),
    }
}

/// The workspace folder exported (`resolveBotWorkspacePath` with
/// an empty request): the whole dedicated home, or the bot's
/// team directory.
fn export_folder(mode: &ComputerMode, bot_id: &str) -> String {
    match mode {
        ComputerMode::Team => format!("bots/{bot_id}"),
        ComputerMode::Dedicated => String::new(),
    }
}

/// `repos.getBot` for export: membership inside the space, not
/// archived, the actor's chat (created when private and missing),
/// and a computer with a home.
pub async fn resolve_bot(
    pool: &PgPool,
    actor: &Actor,
    bot_id: &str,
) -> Result<ExportedBot, BotExportError> {
    ensure_member_threads(
        pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        Some(bot_id),
        false,
    )
    .await?;
    let sql = format!(
        r#"SELECT b.id AS id, b.name AS name, b.description AS description,
                  b.instructions AS instructions, b.color AS color,
                  b."avatarSet" AS avatar_set, b."conversationMode" AS conversation_mode,
                  c."homeKey" AS home_key, c.scope AS computer_scope, t.id AS thread_id
           FROM bots b
           JOIN computers c ON c.id = b."computerId"
           LEFT JOIN threads t ON COALESCE(t."botId", t."memberBotId") = b.id AND {}
           WHERE b."spaceId" = $1 AND b.id = $3 AND b."archivedAt" IS NULL AND {}"#,
        bot_chat_sql!("$2"),
        space_member_sql!("$1", "$2"),
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(bot_id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Err(BotExportError::NotFound);
    };
    let thread_id: Option<String> = row.try_get("thread_id")?;
    let Some(thread_id) = thread_id else {
        return Err(BotExportError::NotFound);
    };
    Ok(ExportedBot {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        instructions: row.try_get("instructions")?,
        color: row.try_get("color")?,
        avatar_set: row.try_get("avatar_set")?,
        conversation_mode: row.try_get("conversation_mode")?,
        thread_id,
        home_key: row.try_get("home_key")?,
        computer_scope: row.try_get("computer_scope")?,
    })
}

fn location(table: &str, column: &str, row_id: &str, owner: &str) -> ContentLocation {
    ContentLocation {
        table: table.to_string(),
        column: column.to_string(),
        row_id: row_id.to_string(),
        owner: owner.to_string(),
    }
}

fn iso_ms(at: &NaiveDateTime) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn dos(at: &NaiveDateTime) -> DosTime {
    DosTime::from_ymdhms(
        i64::from(at.year()),
        at.month(),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
    )
}

struct RawMessage {
    id: String,
    seq: i32,
    role: String,
    blocks: Value,
    bot_id: Option<String>,
    author_user_id: Option<String>,
    reply_to: Option<String>,
    reply_quote: Option<String>,
    reply_quotes: Option<Value>,
    run_id: Option<String>,
    client_nonce: Option<String>,
    created_at: NaiveDateTime,
}

/// One bot's manifest (E2-E5): setup, opened memory, the routines
/// this person may see, workspace files (none for a private bot),
/// and the chat history oldest first in pages of 500.
pub async fn manifest(
    deps: &BotExportDeps,
    actor: &Actor,
    bot: &ExportedBot,
    max_file_bytes: Option<u64>,
) -> Result<Value, BotExportError> {
    let mode = parse_computer_mode(&bot.computer_scope)?;
    let mut conn = deps.pool.acquire().await?;
    let ring = deps.ring.as_deref();

    // Memory of the bot in this space, contents opened.
    let memory_rows = sqlx::query(
        r#"SELECT id, "userId" AS user_id, path, content FROM memory_documents
           WHERE "botId" = $1 AND "spaceId" = $2 ORDER BY path ASC, id ASC"#,
    )
    .bind(&bot.id)
    .bind(actor.space_id.as_str())
    .fetch_all(&mut *conn)
    .await?;
    let mut memory = Vec::with_capacity(memory_rows.len());
    for row in &memory_rows {
        let document_id: String = row.try_get("id")?;
        let owner: String = row.try_get("user_id")?;
        let content_raw: String = row.try_get("content")?;
        let loc = location("memory_documents", "content", &document_id, &owner);
        let content = open_text(&mut conn, ring, actor.space_id.as_str(), &loc, &content_raw)
            .await
            .map_err(|_| {
                BotExportError::Internal(format!(
                    "export: cannot open memory_documents.content for {document_id}"
                ))
            })?;
        memory.push(json!({
            "path": row.try_get::<String, _>("path")?,
            "content": content,
        }));
    }

    // Routines this person may see (routineActorVisibleWhere):
    // their own, a shared bot's, their own creator rows, and
    // group-thread rows, all without a member owner.
    let routine_rows = sqlx::query(
        r#"SELECT name, prompt, crons, timezone FROM routines
           WHERE "botId" = $1 AND "spaceId" = $2 AND (
             "memberUserId" = $3
             OR ("memberUserId" IS NULL AND EXISTS (
                   SELECT 1 FROM bots b WHERE b.id = routines."botId"
                     AND b."conversationMode" = 'shared'))
             OR ("memberUserId" IS NULL AND "userId" = $3)
             OR ("memberUserId" IS NULL AND EXISTS (
                   SELECT 1 FROM threads t WHERE t.id = routines."threadId"
                     AND t."groupId" IS NOT NULL)))
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(&bot.id)
    .bind(actor.space_id.as_str())
    .bind(actor.user_id.as_str())
    .fetch_all(&mut *conn)
    .await?;
    let mut routines = Vec::with_capacity(routine_rows.len());
    for row in &routine_rows {
        routines.push(json!({
            "name": row.try_get::<String, _>("name")?,
            "prompt": row.try_get::<String, _>("prompt")?,
            "crons": row.try_get::<Vec<String>, _>("crons")?,
            "timezone": row.try_get::<String, _>("timezone")?,
        }));
    }

    // Workspace files: none for a private bot; a file over the
    // cap refuses the bot when a cap is given.
    let mut files = Vec::new();
    if !bot.is_private() {
        let oversized = AtomicBool::new(false);
        let on_oversized: &(dyn Fn(u64) + Send + Sync) =
            &|_at_least: u64| oversized.store(true, Ordering::SeqCst);
        let folder = export_folder(&mode, &bot.id);
        let exported = deps
            .workspace
            .export(
                &bot.home_key,
                &folder,
                WorkspaceLimits {
                    max_file_bytes: max_file_bytes.unwrap_or(u64::MAX),
                },
                on_oversized,
            )
            .await
            .map_err(BotExportError::Internal)?;
        if oversized.load(Ordering::SeqCst) {
            return Err(BotExportError::TooLarge);
        }
        for file in exported {
            files.push(export_file(&file.path, &file.content));
        }
    }

    let history = load_history(deps, actor, bot, &mut conn).await?;

    Ok(json!({
        "version": 1,
        "exportedAt": iso_ms(&Utc::now().naive_utc()),
        "bot": {
            "name": bot.name,
            "description": bot.description,
            "instructions": bot.instructions,
            "color": bot.color,
            "avatarSet": match resolve_bot_avatar_set(bot.avatar_set.as_deref()) {
                BotAvatarSet::Rakazo => "rakazo",
                BotAvatarSet::Organic => "organic",
            },
        },
        "memory": memory,
        "routines": routines,
        "files": files,
        "history": history,
    }))
}

/// All messages of the chat, oldest first, read in pages of 500
/// (E3, `loadAllMessages` with peer runs included), each as the
/// page shows it (`toThreadMessage`).
async fn load_history(
    deps: &BotExportDeps,
    actor: &Actor,
    bot: &ExportedBot,
    conn: &mut sqlx::PgConnection,
) -> Result<Vec<Value>, BotExportError> {
    let ring = deps.ring.as_deref();
    let mut newest_first: Vec<RawMessage> = Vec::new();
    let mut cursor: Option<i32> = None;
    loop {
        let rows = sqlx::query(
            r#"SELECT id, seq, role, blocks, "botId" AS bot_id,
                      "authorUserId" AS author_user_id,
                      "replyToMessageId" AS reply_to, "replyQuote" AS reply_quote,
                      "replyQuotes" AS reply_quotes, "runId" AS run_id,
                      "clientNonce" AS client_nonce, "createdAt" AS created_at
               FROM messages
               WHERE "threadId" = $1 AND ($2::integer IS NULL OR seq < $2)
               ORDER BY seq DESC LIMIT $3"#,
        )
        .bind(&bot.thread_id)
        .bind(cursor)
        .bind((MESSAGE_PAGE_SIZE + 1) as i32)
        .fetch_all(&mut *conn)
        .await?;
        let has_older = rows.len() > MESSAGE_PAGE_SIZE;
        let take = rows.len().min(MESSAGE_PAGE_SIZE);
        let page: Vec<RawMessage> = rows[..take]
            .iter()
            .map(|row| {
                Ok(RawMessage {
                    id: row.try_get("id")?,
                    seq: row.try_get("seq")?,
                    role: row.try_get("role")?,
                    blocks: row.try_get("blocks")?,
                    bot_id: row.try_get("bot_id")?,
                    author_user_id: row.try_get("author_user_id")?,
                    reply_to: row.try_get("reply_to")?,
                    reply_quote: row.try_get("reply_quote")?,
                    reply_quotes: row.try_get("reply_quotes")?,
                    run_id: row.try_get("run_id")?,
                    client_nonce: row.try_get("client_nonce")?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()?;
        if let Some(first) = page.last() {
            cursor = Some(first.seq);
        }
        newest_first.extend(page);
        if !has_older {
            break;
        }
    }
    newest_first.reverse();

    // Authors by id (own and parents'), unresolved ones absent.
    let mut author_ids: Vec<String> = Vec::new();
    for row in &newest_first {
        if let Some(id) = &row.author_user_id
            && !author_ids.contains(id)
        {
            author_ids.push(id.clone());
        }
    }
    let by_id: HashMap<String, usize> = newest_first
        .iter()
        .enumerate()
        .map(|(index, row)| (row.id.clone(), index))
        .collect();
    for row in &newest_first {
        if let Some(parent_id) = &row.reply_to
            && let Some(parent) = by_id.get(parent_id).map(|index| &newest_first[*index])
            && let Some(id) = &parent.author_user_id
            && !author_ids.contains(id)
        {
            author_ids.push(id.clone());
        }
    }
    let mut authors: HashMap<String, String> = HashMap::new();
    if !author_ids.is_empty() {
        let rows = sqlx::query(r#"SELECT id, name FROM "user" WHERE id = ANY($1)"#)
            .bind(&author_ids)
            .fetch_all(&mut *conn)
            .await?;
        for row in &rows {
            authors.insert(row.try_get("id")?, row.try_get("name")?);
        }
    }
    let author_of = |user_id: &Option<String>| -> Option<MessageAuthor> {
        let id = user_id.as_ref()?;
        authors.get(id).map(|name| MessageAuthor {
            id: id.clone(),
            name: name.clone(),
        })
    };

    // Open sealed blocks and quotes; blocks must open (a break
    // fails the export), quotes fall back to none when unreadable.
    let space_id = actor.space_id.as_str();
    let mut opened_blocks: Vec<Value> = Vec::with_capacity(newest_first.len());
    let mut opened_quotes: Vec<Option<Value>> = Vec::with_capacity(newest_first.len());
    for row in &newest_first {
        let loc = location("messages", "blocks", &row.id, &bot.thread_id);
        let blocks = open_json(
            ContentSource::Transaction(&mut *conn),
            ring,
            space_id,
            &loc,
            row.blocks.clone(),
        )
        .await
        .map_err(|_| {
            BotExportError::Internal(format!(
                "export: cannot open messages.blocks for {}",
                row.id
            ))
        })?;
        opened_blocks.push(blocks);
        let quotes = match &row.reply_quotes {
            Some(raw) => {
                let loc = location("messages", "replyQuotes", &row.id, &bot.thread_id);
                let opened = open_json(
                    ContentSource::Transaction(&mut *conn),
                    ring,
                    space_id,
                    &loc,
                    raw.clone(),
                )
                .await
                .ok();
                opened
                    .and_then(|value| serde_json::from_value::<Vec<ReplyQuote>>(value).ok())
                    .filter(|quotes| !quotes.is_empty())
                    .and_then(|quotes| serde_json::to_value(quotes).ok())
            }
            None => None,
        };
        opened_quotes.push(quotes);
    }

    let mut history = Vec::with_capacity(newest_first.len());
    for (index, row) in newest_first.iter().enumerate() {
        let mut item = Map::new();
        item.insert("id".into(), Value::String(row.id.clone()));
        item.insert("threadId".into(), Value::String(bot.thread_id.clone()));
        item.insert("seq".into(), json!(i64::from(row.seq)));
        item.insert("role".into(), Value::String(row.role.clone()));
        item.insert("blocks".into(), opened_blocks[index].clone());
        if let Some(bot_id) = &row.bot_id {
            item.insert("botId".into(), Value::String(bot_id.clone()));
        }
        if let Some(author) = author_of(&row.author_user_id) {
            item.insert(
                "author".into(),
                json!({ "id": author.id, "name": author.name }),
            );
        }
        if let Some(reply_to) = &row.reply_to {
            item.insert("replyToMessageId".into(), Value::String(reply_to.clone()));
        }
        if let Some(reply_quote) = &row.reply_quote {
            item.insert("replyQuote".into(), Value::String(reply_quote.clone()));
        }
        if let Some(quotes) = &opened_quotes[index] {
            item.insert("replyQuotes".into(), quotes.clone());
        }
        let parent = row
            .reply_to
            .as_ref()
            .and_then(|id| by_id.get(id))
            .map(|parent_index| {
                let parent_row = &newest_first[*parent_index];
                let parent_blocks = serde_json::from_value::<Vec<MessageBlock>>(
                    opened_blocks[*parent_index].clone(),
                )
                .ok()?;
                let parent_role =
                    serde_json::from_value::<MessageRole>(json!(parent_row.role)).ok()?;
                Some(message_reply_preview(
                    &parent_blocks,
                    parent_role,
                    parent_row.bot_id.clone(),
                    author_of(&parent_row.author_user_id),
                ))
            })
            .unwrap_or_default();
        let preview: Option<Value> = match parent {
            Some(value) => serde_json::to_value(value).ok(),
            None if row.reply_to.is_some() || row.reply_quote.is_some() => Some(Value::Null),
            None => None,
        };
        if let Some(preview) = preview {
            item.insert("replyPreview".into(), preview);
        }
        if let Some(run_id) = &row.run_id {
            item.insert("runId".into(), Value::String(run_id.clone()));
        }
        if let Some(call_id) = call_id_from_client_nonce(row.client_nonce.as_deref()) {
            item.insert("callId".into(), Value::String(call_id));
        }
        item.insert("createdAt".into(), Value::String(iso_ms(&row.created_at)));
        history.push(Value::Object(item));
    }
    Ok(history)
}

fn not_found_rpc() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Resource not found".into(),
        status: 404,
    }
}

fn internal_rpc() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Internal server error".into(),
        status: 500,
    }
}

/// `export/bot` (E1-E5): one bot's manifest, no file-size cap.
/// The RPC dispatch wraps this once TOOL-40 lands.
pub async fn export_bot(
    deps: &BotExportDeps,
    actor: &Actor,
    bot_id: &str,
) -> Result<Value, RpcError> {
    let bot = resolve_bot(&deps.pool, actor, bot_id)
        .await
        .map_err(|error| match error {
            BotExportError::NotFound => not_found_rpc(),
            _ => internal_rpc(),
        })?;
    manifest(deps, actor, &bot, None)
        .await
        .map_err(|_| internal_rpc())
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn json_error(status: StatusCode, body: Value) -> Response {
    no_store((status, axum::Json(body)).into_response())
}

fn server_error() -> Response {
    no_store((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response())
}

/// `Id` validation for the asked-for list (E6): a string of 1 to
/// 64 UTF-16 units without a NUL byte.
fn valid_id(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if text.contains('\0') || utf16_len(text) == 0 || utf16_len(text) > BOT_ID_MAX_LENGTH {
        return None;
    }
    Some(text.to_string())
}

/// The asked-for bot ids (E6): 1 to 1,000 valid ids.
fn parse_bot_ids(value: &Value) -> Option<Vec<String>> {
    let list = value.as_array()?;
    if list.is_empty() || list.len() > BOTS_EXPORT_MAX {
        return None;
    }
    list.iter().map(valid_id).collect()
}

fn deduped(ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(ids.len());
    for id in ids {
        if !out.contains(id) {
            out.push(id.clone());
        }
    }
    out
}

/// Resolve every asked-for bot in order (E6); `None` when any is
/// not one of the space's bots.
async fn resolve_bots(
    pool: &PgPool,
    actor: &Actor,
    ids: &[String],
) -> Result<Vec<ExportedBot>, BotExportError> {
    let mut bots = Vec::with_capacity(ids.len());
    for id in deduped(ids) {
        bots.push(resolve_bot(pool, actor, &id).await?);
    }
    Ok(bots)
}

/// One built bot under the archive accounting (E7): its pretty
/// JSON, or the too-large refusal by name.
enum BuiltBot {
    Ready(Vec<u8>),
    TooLarge,
}

async fn build_bot(
    deps: &BotExportDeps,
    actor: &Actor,
    bot: &ExportedBot,
    path: &str,
    room: u64,
) -> Result<BuiltBot, BotExportError> {
    let manifest = match manifest(deps, actor, bot, Some(EXPORT_MAX_BYTES as u64)).await {
        Ok(manifest) => manifest,
        Err(BotExportError::TooLarge) => return Ok(BuiltBot::TooLarge),
        Err(error) => return Err(error),
    };
    let data = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
    if data.len() as u64 + entry_overhead(path) > room || !importable_json(data.len(), &manifest) {
        return Ok(BuiltBot::TooLarge);
    }
    Ok(BuiltBot::Ready(data))
}

/// `POST /api/bots/export` (E6-E9): build every asked-for bot
/// once and throw it away, then answer a one-time link.
pub async fn post_export(
    State(deps): State<Arc<BotExportDeps>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(actor) = deps.session_actor.actor(&headers).await else {
        return json_error(StatusCode::UNAUTHORIZED, json!({ "error": "Unauthorized" }));
    };
    let content_type_ok = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(';').next().unwrap_or("").trim() == "application/json");
    if !content_type_ok {
        return json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!({ "error": "Send the bots as application/json." }),
        );
    }
    // The body limit middleware (E6): a declared length is
    // checked first; an undeclared one streams with a count.
    let too_large = || {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            axum::Json(json!({ "error": "Request body is too large." })),
        )
            .into_response()
    };
    let bytes = if let Some(declared) = headers.get(header::CONTENT_LENGTH)
        && headers.get(header::TRANSFER_ENCODING).is_none()
    {
        let raw = declared.to_str().unwrap_or("");
        let valid = !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit());
        let within = valid
            && raw
                .parse::<usize>()
                .is_ok_and(|n| n <= POST_BODY_LIMIT_BYTES);
        if !within {
            return too_large();
        }
        match crate::http_body::read_bounded(body, POST_BODY_LIMIT_BYTES).await {
            Some(bytes) => bytes,
            None => return too_large(),
        }
    } else {
        match crate::http_body::read_bounded(body, POST_BODY_LIMIT_BYTES).await {
            Some(bytes) => bytes,
            None => return too_large(),
        }
    };
    let Some(sent) = crate::http_body::parse_json(&bytes) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid request" }),
        );
    };
    let asked = sent
        .as_object()
        .and_then(|object| object.get("botIds"))
        .and_then(parse_bot_ids);
    let Some(asked) = asked else {
        return json_error(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid request" }),
        );
    };
    let bots = match resolve_bots(&deps.pool, &actor, &asked).await {
        Ok(bots) => bots,
        Err(BotExportError::NotFound) => {
            return json_error(StatusCode::NOT_FOUND, json!({ "error": "Not found" }));
        }
        Err(_) => return server_error(),
    };
    // The check pass (E7): every bot built once, nothing kept.
    let paths = bot_export_paths(&bots.iter().map(|bot| bot.name.clone()).collect::<Vec<_>>());
    let mut room = ARCHIVE_MAX_BYTES;
    let mut too_large_names: Vec<String> = Vec::new();
    for (bot, path) in bots.iter().zip(&paths) {
        match build_bot(&deps, &actor, bot, path, room).await {
            Ok(BuiltBot::Ready(data)) => {
                room -= data.len() as u64 + entry_overhead(path);
            }
            Ok(BuiltBot::TooLarge) => too_large_names.push(bot.name.clone()),
            Err(_) => return server_error(),
        }
    }
    if !too_large_names.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(json!({
                "error": "Too large to export",
                "code": "not_exported",
                "tooLarge": too_large_names,
            })),
        )
            .into_response();
    }
    let grant = json!({
        "userId": actor.user_id.as_str(),
        "spaceId": actor.space_id.as_str(),
        "botIds": asked,
    })
    .to_string();
    match export_links::issue_value(&deps.auth, export_links::BOTS_PREFIX, &grant).await {
        Ok(token) => json_error(StatusCode::OK, json!({ "token": token })),
        Err(_) => server_error(),
    }
}

#[derive(Deserialize)]
pub struct DownloadQuery {
    pub token: Option<String>,
}

fn expired() -> Response {
    no_store((StatusCode::GONE, "Export link expired").into_response())
}

/// The channel sink: a bounded channel, so a client that stops
/// reading stops the producer; a failed archive ends the body
/// with an error item. Logs as `bots.export.*` (E11).
struct ChannelSink(tokio::sync::mpsc::Sender<Result<Vec<u8>, std::io::Error>>);

impl ChannelSink {
    async fn fail(&mut self, message: String) {
        let _ = self.0.send(Err(std::io::Error::other(message))).await;
    }
}

impl ZipSink for ChannelSink {
    fn emit<'a>(
        &'a mut self,
        bytes: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), ZipError>> + Send + 'a>> {
        Box::pin(async move {
            self.0
                .send(Ok(bytes.to_vec()))
                .await
                .map_err(|_| ZipError::Aborted)
        })
    }
}

/// `GET /api/bots/export?token=` (E10-E11): spend the link at
/// once, recheck membership and space state, then build the
/// bots again one by one and stream the zip.
pub async fn get_export(
    State(deps): State<Arc<BotExportDeps>>,
    Query(query): Query<DownloadQuery>,
) -> Response {
    let token = query.token.unwrap_or_default();
    let granted =
        match export_links::consume_value(&deps.auth, export_links::BOTS_PREFIX, &token).await {
            Ok(granted) => granted,
            Err(_) => return server_error(),
        };
    let Some(granted) = granted else {
        return expired();
    };
    let grant = serde_json::from_str::<Value>(&granted).ok();
    let parsed = grant.as_ref().and_then(|value| {
        let object = value.as_object()?;
        let user_id = valid_id(object.get("userId")?)?;
        let space_id = valid_id(object.get("spaceId")?)?;
        let bot_ids = parse_bot_ids(object.get("botIds")?)?;
        Some((user_id, space_id, bot_ids))
    });
    let Some((user_id, space_id, bot_ids)) = parsed else {
        return expired();
    };
    let deactivated: Option<Option<NaiveDateTime>> =
        sqlx::query_scalar(r#"SELECT "deactivatedAt" FROM "user" WHERE id = $1"#)
            .bind(&user_id)
            .fetch_optional(&deps.pool)
            .await
            .ok()
            .flatten();
    let Some(deactivated_at) = deactivated else {
        return expired();
    };
    if deactivated_at.is_some() {
        return expired();
    }
    let email: Option<String> = sqlx::query_scalar(
        r#"SELECT u.email FROM space_members sm JOIN "user" u ON u.id = sm."userId"
           WHERE sm."spaceId" = $1 AND sm."userId" = $2"#,
    )
    .bind(&space_id)
    .bind(&user_id)
    .fetch_optional(&deps.pool)
    .await
    .ok()
    .flatten();
    let Some(email) = email else {
        return expired();
    };
    let space_state: Option<(Option<NaiveDateTime>, Option<NaiveDateTime>)> =
        sqlx::query_as(r#"SELECT "pausedAt", "deletingAt" FROM spaces WHERE id = $1"#)
            .bind(&space_id)
            .fetch_optional(&deps.pool)
            .await
            .ok()
            .flatten();
    let Some((paused_at, deleting_at)) = space_state else {
        return expired();
    };
    if paused_at.is_some() || deleting_at.is_some() {
        return expired();
    }
    let actor = Actor {
        user_id: Id::new(user_id.clone()).expect("grant user id validated"),
        space_id: Id::new(space_id.clone()).expect("grant space id validated"),
        email,
        is_deployment_owner: false,
    };
    let bots = match resolve_bots(&deps.pool, &actor, &bot_ids).await {
        Ok(bots) => bots,
        Err(BotExportError::NotFound) => return expired(),
        Err(_) => return server_error(),
    };

    let exported_at = Utc::now().naive_utc();
    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(2);
    let producer_deps = deps.clone();
    tokio::spawn(async move {
        let mut sink = ChannelSink(sender);
        let mut zip = ZipWriter::new(ZipLimits::EXPORT);
        let at = dos(&exported_at);
        let paths = bot_export_paths(&bots.iter().map(|bot| bot.name.clone()).collect::<Vec<_>>());
        let mut room = ARCHIVE_MAX_BYTES;
        let mut outcome: Result<(), ZipError> = Ok(());
        for (bot, path) in bots.iter().zip(&paths) {
            match build_bot(&producer_deps, &actor, bot, path, room).await {
                Ok(BuiltBot::Ready(data)) => {
                    room -= data.len() as u64 + entry_overhead(path);
                    if let Err(error) = zip.file(&mut sink, path, at, &[data]).await {
                        outcome = Err(error);
                        break;
                    }
                }
                Ok(BuiltBot::TooLarge) => {
                    outcome = Err(ZipError::Broken);
                    break;
                }
                Err(_) => {
                    outcome = Err(ZipError::Broken);
                    break;
                }
            }
        }
        if outcome.is_ok()
            && let Err(error) = zip.finish(&mut sink).await
        {
            outcome = Err(error);
        }
        match outcome {
            Ok(()) => {}
            Err(ZipError::Aborted) => {
                tracing::warn!("bots.export.aborted");
            }
            Err(error) => {
                tracing::error!(error = %error, "bots.export.failed");
                sink.fail(error.to_string()).await;
            }
        }
    });
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver
            .recv()
            .await
            .map(|chunk| (chunk.map(axum::body::Bytes::from), receiver))
    });
    let filename = format!("rakazo-bots-{}.zip", exported_at.format("%Y-%m-%d"));
    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/zip"),
    );
    if let Ok(disposition) =
        header::HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
    {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, disposition);
    }
    no_store(response)
}

/// The two HTTP routes (mounted by tests until TOOL-40; see the
/// module note).
pub fn mounted(deps: Arc<BotExportDeps>) -> Router {
    Router::new()
        .route("/api/bots/export", get(get_export).post(post_export))
        .with_state(deps)
}
