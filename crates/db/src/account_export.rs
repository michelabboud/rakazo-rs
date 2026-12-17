//! Account export reads (ACC-17, R): the manifest source and
//! one space's records, decrypted through the content layer.
//! Unreadable reply quotes are left out with one warning; other
//! sealed columns must open or the export fails.
//! TS source: packages/db/src/account/account-export.ts.
//!
//! Divergences from the plan's TS snapshot, verified against
//! both checkouts: the TS export here has no collection,
//! page-app, voice-preference, model-preference, routine-run,
//! event, task, or document record types, and there is no
//! `memory_notes` table in either schema, so those streams
//! contribute nothing. The record set below is exactly the
//! TS checkout's yields.

use chrono::NaiveDateTime;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_auth::content_crypto::ContentLocation;
use rakazo_contracts::artifacts::PageIconColor;
use rakazo_contracts::routines::RoutineEventFilters;

use crate::content_read::{ContentSource, open_json, open_text};
use crate::error::DbError;

pub type Result<T> = std::result::Result<T, DbError>;

/// `AccountExportManifest["user"]`.
#[derive(Clone, Debug, PartialEq)]
pub struct ExportUser {
    pub name: String,
    pub email: String,
    pub timezone: Option<String>,
}

/// One space in the manifest, with its records behind it.
#[derive(Clone, Debug, PartialEq)]
pub struct ExportSpaceMeta {
    pub id: String,
    pub name: String,
    pub created_at: NaiveDateTime,
    pub owner: bool,
}

/// `readAccountExport` (R1): the user and their spaces in
/// space-creation order.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedExport {
    pub user_id: String,
    pub user: ExportUser,
    pub spaces: Vec<ExportSpaceMeta>,
}

/// One artifact's bytes location, for the archive's second pass.
#[derive(Clone, Debug, PartialEq)]
pub struct ArtifactRef {
    pub id: String,
    pub storage_key: String,
}

/// One bot home whose workspace files go in the archive.
#[derive(Clone, Debug, PartialEq)]
pub struct HomeRef {
    pub bot_id: String,
    pub home_key: String,
    pub computer_scope: String,
}

/// One space's decrypted records plus what they reference.
#[derive(Clone, Debug, PartialEq)]
pub struct SpaceRecords {
    pub records: Vec<Value>,
    pub artifacts: Vec<ArtifactRef>,
    pub homes: Vec<HomeRef>,
}

fn iso(at: &NaiveDateTime) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn iso_or_null(at: &Option<NaiveDateTime>) -> Value {
    match at {
        Some(at) => json!(iso(at)),
        None => Value::Null,
    }
}

fn col<T>(row: &PgRow, name: &str) -> T
where
    T: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    row.try_get(name)
        .unwrap_or_else(|_| panic!("export column {name} missing or undecodable"))
}

type PgRow = sqlx::postgres::PgRow;

/// R1: the manifest source. Fails when the user does not exist.
pub async fn prepare(pool: &PgPool, user_id: &str) -> Result<PreparedExport> {
    let user_row = sqlx::query(r#"SELECT name, email, timezone FROM "user" WHERE id = $1"#)
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    let Some(user_row) = user_row else {
        return Err(DbError::Message("export user not found".to_string()));
    };
    let rows = sqlx::query(
        r#"SELECT sm.role AS role, s.id AS id, s.name AS name, s."createdAt" AS created_at
           FROM space_members sm
           JOIN spaces s ON s.id = sm."spaceId"
           WHERE sm."userId" = $1 AND s."deletingAt" IS NULL
           ORDER BY s."createdAt" ASC, sm."spaceId" ASC"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let spaces = rows
        .iter()
        .map(|row| ExportSpaceMeta {
            id: col(row, "id"),
            name: col(row, "name"),
            created_at: col(row, "created_at"),
            owner: col::<String>(row, "role") == "owner",
        })
        .collect();
    Ok(PreparedExport {
        user_id: user_id.to_string(),
        user: ExportUser {
            name: col(&user_row, "name"),
            email: col(&user_row, "email"),
            timezone: col(&user_row, "timezone"),
        },
        spaces,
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

/// Opens one sealed JSON column; plaintext passes through.
async fn open_json_col(
    conn: &mut PgConnection,
    ring: Option<&rakazo_auth::content_rows::ContentKeyRing>,
    space_id: &str,
    loc: &ContentLocation,
    value: Value,
) -> Result<Value> {
    open_json(ContentSource::Transaction(conn), ring, space_id, loc, value)
        .await
        .map_err(|_| DbError::Message(format!("export: cannot open {}.{}", loc.table, loc.column)))
}

/// Opens one sealed text column; plaintext passes through.
async fn open_text_col(
    conn: &mut PgConnection,
    ring: Option<&rakazo_auth::content_rows::ContentKeyRing>,
    space_id: &str,
    loc: &ContentLocation,
    value: &str,
) -> Result<String> {
    open_text(conn, ring, space_id, loc, value)
        .await
        .map_err(|_| DbError::Message(format!("export: cannot open {}.{}", loc.table, loc.column)))
}

/// The reply quotes a message exports (exportedReplyQuotes):
/// absent when null or unreadable, with one warning line.
fn exported_reply_quotes(message_id: &str, stored: &Value) -> Option<Value> {
    if stored.is_null() {
        return None;
    }
    let parsed: std::result::Result<Vec<rakazo_contracts::threads::ReplyQuote>, _> =
        serde_json::from_value(stored.clone());
    let quotes = match parsed {
        Ok(quotes)
            if quotes.iter().all(|q| {
                !q.quote.is_empty() && q.comment.as_deref().is_none_or(|c| !c.is_empty())
            }) =>
        {
            quotes
        }
        _ => {
            tracing::warn!(
                table = "messages",
                column = "replyQuotes",
                id = message_id,
                "A reply's quotes cannot be read; the archive leaves them out"
            );
            return None;
        }
    };
    Some(json!(quotes))
}

/// Routine event filters (R validation): an unreadable value
/// exports as {} so the archive never stops for it.
fn exported_event_filters(routine_id: &str, stored: &Value) -> Value {
    match serde_json::from_value::<RoutineEventFilters>(stored.clone()) {
        Ok(_) => stored.clone(),
        Err(_) => {
            tracing::warn!(
                table = "routines",
                column = "eventFilters",
                id = routine_id,
                "routine event filters cannot be read; exporting empty filters"
            );
            json!({})
        }
    }
}

fn page_icon_color(stored: &Option<String>) -> Value {
    match stored {
        Some(word) => {
            let valid: Option<PageIconColor> = serde_json::from_value(json!(word)).ok();
            match valid {
                Some(_) => json!(word),
                None => Value::Null,
            }
        }
        None => Value::Null,
    }
}

/// One space's records in archive order (R2), decrypted.
/// Artifacts and homes come back from what the records wrote.
pub async fn space_records(
    pool: &PgPool,
    ring: Option<&rakazo_auth::content_rows::ContentKeyRing>,
    user_id: &str,
    space: &ExportSpaceMeta,
) -> Result<SpaceRecords> {
    let mut conn = pool.acquire().await?;
    let space_id = space.id.as_str();
    let mut records: Vec<Value> = Vec::new();
    let mut artifacts: Vec<ArtifactRef> = Vec::new();

    // Bot sections.
    let rows = sqlx::query(
        r#"SELECT id, name, position, "createdAt" AS created_at FROM bot_sections
           WHERE "spaceId" = $1 AND "userId" = $2
           ORDER BY position ASC, "createdAt" ASC, id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    for row in &rows {
        records.push(json!({
            "type": "bot_section",
            "id": col::<String>(row, "id"),
            "name": col::<String>(row, "name"),
            "position": col::<i32>(row, "position"),
            "createdAt": iso(&col::<NaiveDateTime>(row, "created_at")),
        }));
    }

    // Bots.
    let rows = sqlx::query(
        r#"SELECT id, name, description, instructions, color, "avatarSet" AS avatar_set,
                  "notifyOnFinish" AS notify_on_finish, pinned, position, "sectionId" AS section_id,
                  "archivedAt" AS archived_at, "parentBotId" AS parent_bot_id,
                  "memoryScope" AS memory_scope, "voiceId" AS voice_id, "autoSpeak" AS auto_speak,
                  "modelProvider" AS model_provider, "modelId" AS model_id,
                  "thinkingLevel" AS thinking_level, "disabledBuiltinTools" AS disabled_tools,
                  "teamChatAmbientEnabled" AS team_chat_ambient,
                  "teamChatRules" AS team_chat_rules,
                  "crossSpaceCommunication" AS cross_space,
                  "fleetManagement" AS fleet_management,
                  "dailyCheckIns" AS daily_check_ins,
                  "replyMode" AS reply_mode, "conversationMode" AS conversation_mode,
                  "createdAt" AS created_at
           FROM bots WHERE "spaceId" = $1 AND "userId" = $2
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut bot_ids: Vec<String> = Vec::new();
    for row in &rows {
        let id: String = col(row, "id");
        bot_ids.push(id.clone());
        let conversation_mode: String = col(row, "conversation_mode");
        let tools: Vec<String> = col(row, "disabled_tools");
        records.push(json!({
            "type": "bot",
            "id": id,
            "name": col::<String>(row, "name"),
            "description": col::<String>(row, "description"),
            "instructions": col::<String>(row, "instructions"),
            "color": col::<String>(row, "color"),
            "avatarSet": col::<String>(row, "avatar_set"),
            "notifyOnFinish": col::<bool>(row, "notify_on_finish"),
            "pinned": col::<bool>(row, "pinned"),
            "position": col::<i32>(row, "position"),
            "sectionId": col::<Option<String>>(row, "section_id"),
            "archivedAt": iso_or_null(&col::<Option<NaiveDateTime>>(row, "archived_at")),
            "parentBotId": Value::Null,
            "memoryScope": col::<Option<String>>(row, "memory_scope"),
            "voiceId": col::<Option<String>>(row, "voice_id"),
            "autoSpeak": col::<bool>(row, "auto_speak"),
            "modelProvider": col::<Option<String>>(row, "model_provider"),
            "modelId": col::<Option<String>>(row, "model_id"),
            "thinkingLevel": col::<Option<String>>(row, "thinking_level"),
            "disabledBuiltinTools": tools,
            "teamChatAmbientEnabled": col::<bool>(row, "team_chat_ambient"),
            "teamChatRules": col::<String>(row, "team_chat_rules"),
            "crossSpaceCommunication": col::<bool>(row, "cross_space"),
            "dailyCheckIns": col::<bool>(row, "daily_check_ins"),
            "fleetManagement": col::<bool>(row, "fleet_management"),
            "replyMode": if col::<String>(row, "reply_mode") == "messages" { "messages" } else { "chat" },
            "conversationMode": if conversation_mode == "private" { "private" } else { "shared" },
            "createdAt": iso(&col::<NaiveDateTime>(row, "created_at")),
        }));
        // parentBotId fills in below, once every bot id is known.
    }
    // ownBot filtering needs the full set; patch parentBotId now.
    {
        let parents: Vec<Option<String>> =
            rows.iter().map(|row| col(row, "parent_bot_id")).collect();
        let bot_records: Vec<&mut Value> = records
            .iter_mut()
            .filter(|record| record["type"] == "bot")
            .collect();
        for (record, parent) in bot_records.into_iter().zip(parents) {
            record["parentBotId"] = match parent {
                Some(id) if bot_ids.contains(&id) => json!(id),
                _ => Value::Null,
            };
        }
    }
    let own_bot = |id: &Option<String>| -> Value {
        match id {
            Some(id) if bot_ids.contains(id) => json!(id),
            _ => Value::Null,
        }
    };

    // Chat groups.
    let group_rows = sqlx::query(
        r#"SELECT id, name, pinned, "sectionId" AS section_id, "archivedAt" AS archived_at,
                  "createdAt" AS created_at
           FROM chat_groups WHERE "spaceId" = $1 AND "userId" = $2
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut group_ids: Vec<String> = Vec::new();
    for row in &group_rows {
        let id: String = col(row, "id");
        group_ids.push(id.clone());
        let members: Vec<String> = sqlx::query_scalar(
            r#"SELECT "botId" FROM chat_group_members WHERE "groupId" = $1
               ORDER BY "createdAt" ASC, id ASC"#,
        )
        .bind(&id)
        .fetch_all(&mut *conn)
        .await?;
        let kept: Vec<Value> = members
            .iter()
            .filter(|bot| bot_ids.contains(bot))
            .map(|bot| json!(bot))
            .collect();
        records.push(json!({
            "type": "chat_group",
            "id": id,
            "name": col::<String>(row, "name"),
            "pinned": col::<bool>(row, "pinned"),
            "sectionId": col::<Option<String>>(row, "section_id"),
            "archivedAt": iso_or_null(&col::<Option<NaiveDateTime>>(row, "archived_at")),
            "botIds": kept,
            "createdAt": iso(&col::<NaiveDateTime>(row, "created_at")),
        }));
    }
    let own_group = |id: &Option<String>| -> Value {
        match id {
            Some(id) if group_ids.contains(id) => json!(id),
            _ => Value::Null,
        }
    };

    // Pages and their versions.
    let pages = sqlx::query(
        r#"SELECT id, "botId" AS bot_id, "groupId" AS group_id, title, icon,
                  "iconColor" AS icon_color, "pinnedAt" AS pinned_at,
                  "currentVersion" AS current_version, "createdAt" AS created_at,
                  "updatedAt" AS updated_at
           FROM pages
           WHERE "spaceId" = $1 AND "userId" = $2 AND "memberUserId" IS NULL
           ORDER BY id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    for page in &pages {
        let page_id: String = col(page, "id");
        let current_version: i32 = col(page, "current_version");
        records.push(json!({
            "type": "page",
            "id": page_id,
            "botId": own_bot(&col::<Option<String>>(page, "bot_id")),
            "groupId": own_group(&col::<Option<String>>(page, "group_id")),
            "title": col::<String>(page, "title"),
            "icon": col::<Option<String>>(page, "icon"),
            "iconColor": page_icon_color(&col::<Option<String>>(page, "icon_color")),
            "pinnedAt": iso_or_null(&col::<Option<NaiveDateTime>>(page, "pinned_at")),
            "currentVersion": current_version,
            "createdAt": iso(&col::<NaiveDateTime>(page, "created_at")),
            "updatedAt": iso(&col::<NaiveDateTime>(page, "updated_at")),
        }));
        let versions = sqlx::query(
            r#"SELECT id, version, title, source, "createdAt" AS created_at
               FROM page_versions
               WHERE "pageId" = $1 AND version > 0 AND version <= $2
               ORDER BY version ASC"#,
        )
        .bind(&page_id)
        .bind(current_version)
        .fetch_all(&mut *conn)
        .await?;
        for version in &versions {
            records.push(json!({
                "type": "page_version",
                "id": col::<String>(version, "id"),
                "version": col::<i32>(version, "version"),
                "title": col::<String>(version, "title"),
                "source": col::<String>(version, "source"),
                "pageId": page_id,
                "createdAt": iso(&col::<NaiveDateTime>(version, "created_at")),
            }));
        }
    }

    // Threads and their messages.
    let mut thread_ids: Vec<String> = Vec::new();
    let threads = sqlx::query(
        r#"SELECT t.id AS id, t."botId" AS bot_id, t."groupId" AS group_id,
                  t."helperBotId" AS helper_bot_id, t."memberBotId" AS member_bot_id,
                  COALESCE(mb.name, '') AS member_bot_name,
                  t."historyCompactedUpToSeq" AS compacted_up_to,
                  t."historyCompactionSummary" AS compaction_summary,
                  t."userId" AS thread_user_id,
                  t."createdAt" AS created_at
           FROM threads t
           LEFT JOIN bots mb ON mb.id = t."memberBotId"
           WHERE t."spaceId" = $1 AND t."userId" = $2 AND t."externalConversationId" IS NULL
             AND (
               (t."memberUserId" IS NULL AND (
                 t."botId" = ANY($3) OR t."groupId" = ANY($4) OR t."helperBotId" = ANY($3)))
               OR (t."memberUserId" = $2 AND t."memberBotId" IS NOT NULL)
             )
           ORDER BY t.id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(&bot_ids)
    .bind(&group_ids)
    .fetch_all(&mut *conn)
    .await?;
    for thread in &threads {
        let thread_id: String = col(thread, "id");
        thread_ids.push(thread_id.clone());
        let summary_raw: Option<String> = col(thread, "compaction_summary");
        let summary = match &summary_raw {
            Some(text) => {
                let loc = location(
                    "threads",
                    "historyCompactionSummary",
                    &thread_id,
                    &col::<String>(thread, "thread_user_id"),
                );
                Some(open_text_col(&mut conn, ring, space_id, &loc, text).await?)
            }
            None => None,
        };
        let mut record = json!({
            "type": "thread",
            "id": thread_id,
            "botId": col::<Option<String>>(thread, "bot_id"),
            "groupId": col::<Option<String>>(thread, "group_id"),
            "helperBotId": col::<Option<String>>(thread, "helper_bot_id"),
            "historyCompactedUpToSeq": col::<Option<i32>>(thread, "compacted_up_to"),
            "historyCompactionSummary": summary,
            "createdAt": iso(&col::<NaiveDateTime>(thread, "created_at")),
        });
        let member_bot_id: Option<String> = col(thread, "member_bot_id");
        if let Some(member_bot_id) = member_bot_id {
            record["memberBotId"] = json!(member_bot_id);
            record["memberBotName"] = json!(col::<String>(thread, "member_bot_name"));
        }
        records.push(record);

        let messages = sqlx::query(
            r#"SELECT id, seq, role, blocks, "botId" AS bot_id, "replyToMessageId" AS reply_to,
                      "replyQuote" AS reply_quote, "replyQuotes" AS reply_quotes,
                      "pinnedAt" AS pinned_at, "createdAt" AS created_at
               FROM messages WHERE "threadId" = $1 ORDER BY seq ASC"#,
        )
        .bind(&thread_id)
        .fetch_all(&mut *conn)
        .await?;
        for message in &messages {
            let message_id: String = col(message, "id");
            let blocks_raw: Value = col(message, "blocks");
            let loc = location("messages", "blocks", &message_id, &thread_id);
            let blocks = open_json_col(&mut conn, ring, space_id, &loc, blocks_raw).await?;
            let quotes_raw: Option<Value> = col(message, "reply_quotes");
            let quotes_opened = match quotes_raw {
                Some(raw) => {
                    let quotes_loc = location("messages", "replyQuotes", &message_id, &thread_id);
                    Some(open_json_col(&mut conn, ring, space_id, &quotes_loc, raw).await?)
                }
                None => None,
            };
            let mut record = json!({
                "type": "message",
                "id": message_id,
                "seq": col::<i32>(message, "seq"),
                "role": col::<String>(message, "role"),
                "blocks": blocks,
                "botId": own_bot(&col::<Option<String>>(message, "bot_id")),
                "replyToMessageId": col::<Option<String>>(message, "reply_to"),
                "replyQuote": col::<Option<String>>(message, "reply_quote"),
                "threadId": thread_id,
                "createdAt": iso(&col::<NaiveDateTime>(message, "created_at")),
            });
            if let Some(opened) = &quotes_opened
                && let Some(quotes) = exported_reply_quotes(&message_id, opened)
            {
                record["replyQuotes"] = quotes;
            }
            let pinned_at: Option<NaiveDateTime> = col(message, "pinned_at");
            if let Some(pinned_at) = pinned_at {
                record["pinnedAt"] = json!(iso(&pinned_at));
            }
            records.push(record);
        }
    }
    let own_thread = |id: &Option<String>| -> Value {
        match id {
            Some(id) if thread_ids.contains(id) => json!(id),
            _ => Value::Null,
        }
    };

    // Artifacts: roots then versions (memberUserId null only).
    let push_artifact =
        |row: &PgRow, records: &mut Vec<Value>, artifacts: &mut Vec<ArtifactRef>| {
            let id: String = col(row, "id");
            artifacts.push(ArtifactRef {
                id: id.clone(),
                storage_key: col(row, "storage_key"),
            });
            records.push(json!({
                "type": "artifact",
                "id": id,
                "botId": own_bot(&col::<Option<String>>(row, "bot_id")),
                "groupId": own_group(&col::<Option<String>>(row, "group_id")),
                "name": col::<String>(row, "name"),
                "description": col::<Option<String>>(row, "description"),
                "mimeType": col::<String>(row, "mime_type"),
                "size": i64::from(col::<i32>(row, "size")),
                "hash": col::<String>(row, "hash"),
                "rootArtifactId": col::<Option<String>>(row, "root_artifact_id"),
                "version": col::<i32>(row, "version"),
                "standalone": col::<bool>(row, "standalone"),
                "createdAt": iso(&col::<NaiveDateTime>(row, "created_at")),
            }));
        };
    let roots = sqlx::query(
        r#"SELECT id, "botId" AS bot_id, "groupId" AS group_id, name,
                  description, "mimeType" AS mime_type, size, hash,
                  "rootArtifactId" AS root_artifact_id, version, standalone,
                  "storageKey" AS storage_key, "createdAt" AS created_at
           FROM artifacts
           WHERE "spaceId" = $1 AND "userId" = $2 AND "memberUserId" IS NULL
             AND "rootArtifactId" IS NULL
           ORDER BY id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    for root in &roots {
        push_artifact(root, &mut records, &mut artifacts);
        let root_id: String = col(root, "id");
        let versions = sqlx::query(
            r#"SELECT id, "botId" AS bot_id, "groupId" AS group_id, name,
                      description, "mimeType" AS mime_type, size, hash,
                      "rootArtifactId" AS root_artifact_id, version, standalone,
                      "storageKey" AS storage_key, "createdAt" AS created_at
               FROM artifacts
               WHERE "spaceId" = $1 AND "userId" = $2 AND "memberUserId" IS NULL
                 AND "rootArtifactId" = $3
               ORDER BY version ASC"#,
        )
        .bind(space_id)
        .bind(user_id)
        .bind(&root_id)
        .fetch_all(&mut *conn)
        .await?;
        for version in &versions {
            push_artifact(version, &mut records, &mut artifacts);
        }
    }
    // Memory documents and revisions.
    let documents = sqlx::query(
        r#"SELECT id, "botId" AS bot_id, scope, path, content, revision,
                  "createdAt" AS created_at, "updatedAt" AS updated_at
           FROM memory_documents
           WHERE "spaceId" = $1 AND "userId" = $2
             AND ("botId" IS NULL OR "botId" = ANY($3))
           ORDER BY id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(&bot_ids)
    .fetch_all(&mut *conn)
    .await?;
    for document in &documents {
        let document_id: String = col(document, "id");
        let content_raw: String = col(document, "content");
        let loc = location("memory_documents", "content", &document_id, user_id);
        let content = open_text_col(&mut conn, ring, space_id, &loc, &content_raw).await?;
        records.push(json!({
            "type": "memory_document",
            "id": document_id,
            "botId": col::<Option<String>>(document, "bot_id"),
            "scope": col::<String>(document, "scope"),
            "path": col::<String>(document, "path"),
            "content": content,
            "revision": col::<i32>(document, "revision"),
            "createdAt": iso(&col::<NaiveDateTime>(document, "created_at")),
            "updatedAt": iso(&col::<NaiveDateTime>(document, "updated_at")),
        }));
        let revisions = sqlx::query(
            r#"SELECT id, revision, content, "sourceThreadId" AS source_thread_id,
                      "createdAt" AS created_at
               FROM memory_revisions WHERE "documentId" = $1 AND revision > -1
               ORDER BY revision ASC"#,
        )
        .bind(&document_id)
        .fetch_all(&mut *conn)
        .await?;
        for revision in &revisions {
            let revision_id: String = col(revision, "id");
            let content_raw: String = col(revision, "content");
            let loc = location("memory_revisions", "content", &revision_id, &document_id);
            let content = open_text_col(&mut conn, ring, space_id, &loc, &content_raw).await?;
            records.push(json!({
                "type": "memory_revision",
                "id": revision_id,
                "documentId": document_id,
                "revision": col::<i32>(revision, "revision"),
                "content": content,
                "sourceThreadId": own_thread(&col::<Option<String>>(revision, "source_thread_id")),
                "createdAt": iso(&col::<NaiveDateTime>(revision, "created_at")),
            }));
        }
    }

    // The exporter's own member memory documents.
    let member_docs = sqlx::query(
        r#"SELECT d.id AS id, d."botId" AS bot_id, COALESCE(b.name, '') AS bot_name,
                  d.path AS path, d.content AS content, d.revision AS revision,
                  d."createdAt" AS created_at, d."updatedAt" AS updated_at
           FROM member_memory_documents d
           LEFT JOIN bots b ON b.id = d."botId"
           WHERE d."spaceId" = $1 AND d."memberUserId" = $2
           ORDER BY d.id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    for document in &member_docs {
        let document_id: String = col(document, "id");
        let revision_cap: i32 = col(document, "revision");
        let content_raw: String = col(document, "content");
        let loc = location(
            "member_memory_documents",
            "content",
            &document_id,
            &col::<String>(document, "bot_id"),
        );
        let content = open_text_col(&mut conn, ring, space_id, &loc, &content_raw).await?;
        records.push(json!({
            "type": "member_memory_document",
            "id": document_id,
            "botId": col::<String>(document, "bot_id"),
            "botName": col::<String>(document, "bot_name"),
            "path": col::<String>(document, "path"),
            "content": content,
            "revision": revision_cap,
            "createdAt": iso(&col::<NaiveDateTime>(document, "created_at")),
            "updatedAt": iso(&col::<NaiveDateTime>(document, "updated_at")),
        }));
        let revisions = sqlx::query(
            r#"SELECT id, revision, content, "sourceThreadId" AS source_thread_id,
                      "createdAt" AS created_at
               FROM member_memory_revisions
               WHERE "documentId" = $1 AND revision > -1 AND revision <= $2
               ORDER BY revision ASC"#,
        )
        .bind(&document_id)
        .bind(revision_cap)
        .fetch_all(&mut *conn)
        .await?;
        for revision in &revisions {
            let revision_id: String = col(revision, "id");
            let content_raw: String = col(revision, "content");
            let loc = location(
                "member_memory_revisions",
                "content",
                &revision_id,
                &document_id,
            );
            let content = open_text_col(&mut conn, ring, space_id, &loc, &content_raw).await?;
            records.push(json!({
                "type": "member_memory_revision",
                "id": revision_id,
                "documentId": document_id,
                "revision": col::<i32>(revision, "revision"),
                "content": content,
                "sourceThreadId": own_thread(&col::<Option<String>>(revision, "source_thread_id")),
                "createdAt": iso(&col::<NaiveDateTime>(revision, "created_at")),
            }));
        }
    }

    // Routines (eventFilters validated with {} fallback).
    let routines = sqlx::query(
        r#"SELECT id, "botId" AS bot_id, "threadId" AS thread_id, name, prompt, crons,
                  timezone, active, notify, "inChat" AS in_chat,
                  "messageProvider" AS message_provider, "eventFilters" AS event_filters,
                  "modelProvider" AS model_provider, "modelId" AS model_id,
                  "thinkingLevel" AS thinking_level, watch, "endsAt" AS ends_at,
                  "createdAt" AS created_at
           FROM routines
           WHERE "spaceId" = $1 AND "userId" = $2 AND "botId" = ANY($3) AND "memberUserId" IS NULL
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(&bot_ids)
    .fetch_all(&mut *conn)
    .await?;
    for routine in &routines {
        let routine_id: String = col(routine, "id");
        let filters_raw: Value = col(routine, "event_filters");
        records.push(json!({
            "type": "routine",
            "id": routine_id,
            "botId": col::<String>(routine, "bot_id"),
            "threadId": own_thread(&col::<Option<String>>(routine, "thread_id")),
            "name": col::<String>(routine, "name"),
            "prompt": col::<String>(routine, "prompt"),
            "crons": col::<Vec<String>>(routine, "crons"),
            "timezone": col::<String>(routine, "timezone"),
            "active": col::<bool>(routine, "active"),
            "notify": col::<bool>(routine, "notify"),
            "inChat": col::<bool>(routine, "in_chat"),
            "messageProvider": col::<Option<String>>(routine, "message_provider"),
            "eventFilters": exported_event_filters(&routine_id, &filters_raw),
            "modelProvider": col::<Option<String>>(routine, "model_provider"),
            "modelId": col::<Option<String>>(routine, "model_id"),
            "thinkingLevel": col::<Option<String>>(routine, "thinking_level"),
            "watch": col::<Option<Value>>(routine, "watch"),
            "endsAt": iso_or_null(&col::<Option<NaiveDateTime>>(routine, "ends_at")),
            "createdAt": iso(&col::<NaiveDateTime>(routine, "created_at")),
        }));
    }

    // Scratchpad items.
    let items = sqlx::query(
        r#"SELECT id, "botId" AS bot_id, title, status, notes,
                  "createdAt" AS created_at, "updatedAt" AS updated_at
           FROM scratchpad_items
           WHERE "spaceId" = $1 AND "userId" = $2 AND "botId" = ANY($3) AND "memberUserId" IS NULL
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(&bot_ids)
    .fetch_all(&mut *conn)
    .await?;
    for item in &items {
        records.push(json!({
            "type": "scratchpad_item",
            "id": col::<String>(item, "id"),
            "botId": col::<String>(item, "bot_id"),
            "title": col::<String>(item, "title"),
            "status": col::<String>(item, "status"),
            "notes": col::<String>(item, "notes"),
            "createdAt": iso(&col::<NaiveDateTime>(item, "created_at")),
            "updatedAt": iso(&col::<NaiveDateTime>(item, "updated_at")),
        }));
    }

    // Agent skills written by the person.
    let skills = sqlx::query(
        r#"SELECT id, name, description, content, files, "createdAt" AS created_at
           FROM agent_skills
           WHERE "spaceId" = $1 AND "userId" = $2 AND source = 'user'
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    for skill in &skills {
        records.push(json!({
            "type": "agent_skill",
            "id": col::<String>(skill, "id"),
            "name": col::<String>(skill, "name"),
            "description": col::<String>(skill, "description"),
            "content": col::<String>(skill, "content"),
            "files": col::<Option<Value>>(skill, "files"),
            "createdAt": iso(&col::<NaiveDateTime>(skill, "created_at")),
        }));
    }

    // Board and tickets, owner only.
    if space.owner {
        let board = sqlx::query(
            r#"SELECT id, name, "ticketPrefix" AS ticket_prefix FROM boards
               WHERE "spaceId" = $1"#,
        )
        .bind(space_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(board) = board {
            let board_id: String = col(&board, "id");
            records.push(json!({
                "type": "board",
                "id": board_id,
                "name": col::<String>(&board, "name"),
                "ticketPrefix": col::<String>(&board, "ticket_prefix"),
            }));
            let tickets = sqlx::query(
                r#"SELECT id, number, title, description, status, priority,
                          "assigneeBotId" AS assignee_bot_id,
                          "createdByBotId" AS created_by_bot_id,
                          "createdByUserId" AS created_by_user_id,
                          "createdAt" AS created_at, "updatedAt" AS updated_at,
                          "completedAt" AS completed_at, "archivedAt" AS archived_at
                   FROM tickets WHERE "boardId" = $1 AND "spaceId" = $2
                   ORDER BY number ASC"#,
            )
            .bind(&board_id)
            .bind(space_id)
            .fetch_all(&mut *conn)
            .await?;
            for ticket in &tickets {
                let ticket_id: String = col(ticket, "id");
                records.push(json!({
                    "type": "ticket",
                    "id": ticket_id,
                    "number": col::<i32>(ticket, "number"),
                    "title": col::<String>(ticket, "title"),
                    "description": col::<String>(ticket, "description"),
                    "status": col::<String>(ticket, "status"),
                    "priority": col::<String>(ticket, "priority"),
                    "assigneeBotId": own_bot(&col::<Option<String>>(ticket, "assignee_bot_id")),
                    "createdByBotId": own_bot(&col::<Option<String>>(ticket, "created_by_bot_id")),
                    "createdByExporter": col::<Option<String>>(ticket, "created_by_user_id").as_deref() == Some(user_id),
                    "createdAt": iso(&col::<NaiveDateTime>(ticket, "created_at")),
                    "updatedAt": iso(&col::<NaiveDateTime>(ticket, "updated_at")),
                    "completedAt": iso_or_null(&col::<Option<NaiveDateTime>>(ticket, "completed_at")),
                    "archivedAt": iso_or_null(&col::<Option<NaiveDateTime>>(ticket, "archived_at")),
                }));
                let comments = sqlx::query(
                    r#"SELECT id, "authorBotId" AS author_bot_id,
                              "authorUserId" AS author_user_id, body,
                              "createdAt" AS created_at
                       FROM ticket_comments WHERE "ticketId" = $1
                       ORDER BY "createdAt" ASC, id ASC"#,
                )
                .bind(&ticket_id)
                .fetch_all(&mut *conn)
                .await?;
                for comment in &comments {
                    records.push(json!({
                        "type": "ticket_comment",
                        "id": col::<String>(comment, "id"),
                        "ticketId": ticket_id,
                        "authorBotId": own_bot(&col::<Option<String>>(comment, "author_bot_id")),
                        "authoredByExporter": col::<Option<String>>(comment, "author_user_id").as_deref() == Some(user_id),
                        "body": col::<String>(comment, "body"),
                        "createdAt": iso(&col::<NaiveDateTime>(comment, "created_at")),
                    }));
                }
            }
        }
    }

    // Homes: exported bots with a computer.
    let home_rows = sqlx::query(
        r#"SELECT b.id AS bot_id, c."homeKey" AS home_key, c.scope AS scope
           FROM bots b
           JOIN computers c ON c.id = b."computerId"
           WHERE b."spaceId" = $1 AND b."userId" = $2 AND b.id = ANY($3)
             AND b."computerId" IS NOT NULL
           ORDER BY b."createdAt" ASC, b.id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(&bot_ids)
    .fetch_all(&mut *conn)
    .await?;
    let homes = home_rows
        .iter()
        .map(|row| HomeRef {
            bot_id: col(row, "bot_id"),
            home_key: col(row, "home_key"),
            computer_scope: col(row, "scope"),
        })
        .collect();

    Ok(SpaceRecords {
        records,
        artifacts,
        homes,
    })
}
