//! Record rows (S3–S10): each archive record becomes its
//! row(s) in a tenant transaction, ids remapped as it
//! goes; messages spool for `messages.rs`. TS source:
//! `account-import.ts` (`importRecord` and the `import*`
//! functions).

use chrono::{DateTime, Utc};
use rakazo_auth::content_crypto::{ContentLocation, seal_text};
use rakazo_contracts::account::AccountExportRecord;
use rakazo_contracts::ids::IsoDate;
use rakazo_contracts::models::canonical_pi_provider_id;
use super::{
    ImportActor, ImportDeps, ImportFailure, PendingArtifact, SpaceImport,
    missing, tenant_write, unreadable,
};

pub(super) fn ts(value: &IsoDate) -> DateTime<Utc> {
    value.to_chrono().with_timezone(&Utc)
}

pub(super) fn ts_opt(value: &Option<IsoDate>) -> Option<DateTime<Utc>> {
    value.as_ref().map(ts)
}

/// TS `providerAllowed` over the deployment allowlist
/// environment (model-provider-allowlist.ts).
fn provider_allowed(provider: &str) -> bool {
    let Ok(raw) = std::env::var("RAKAZO_MODEL_PROVIDER_ALLOWLIST") else {
        return true;
    };
    let entries: Vec<String> = raw
        .split(',')
        .map(|entry| entry.trim().to_owned())
        .filter(|entry| !entry.is_empty())
        .collect();
    entries.is_empty()
        || entries.iter().any(|entry| {
            canonical_pi_provider_id(&entry.to_lowercase())
                == canonical_pi_provider_id(provider)
        })
}

/// S5: thinking level always carries; provider and model
/// only when the provider is allowed in this deployment.
pub(super) fn carried_pin(
    provider: &Option<String>,
    model: &Option<String>,
    thinking: &Option<String>,
) -> (Option<String>, Option<String>, Option<String>) {
    let allowed = provider.as_deref().is_some_and(provider_allowed);
    (
        if allowed { provider.clone() } else { None },
        if allowed { model.clone() } else { None },
        thinking.clone(),
    )
}

/// TS `organicAvatarFamily` (core avatar-shape.ts): the
/// Java-style identity hash over UTF-16 units, modulo
/// the ten families.
pub(super) fn organic_avatar_family(identity: &str) -> i64 {
    let mut hash: i32 = 0;
    for unit in identity.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(unit as i32);
    }
    i64::from(hash).abs() % 10
}

/// Seals one memory text column when the deployment has
/// a key ring, as the ordinary writers do; plaintext
/// passes through in a keyless deployment.
async fn seal_memory(
    deps: &ImportDeps<'_>,
    space_id: &str,
    table: &str,
    row_id: &str,
    owner: &str,
    plaintext: &str,
) -> Result<String, ImportFailure> {
    let Some(ring) = deps.ring else {
        return Ok(plaintext.to_owned());
    };
    let key = crate::space_keys::ensure_current_key(deps.pool, ring, space_id).await?;
    match key {
        Some(key) => Ok(seal_text(
            &key,
            &ContentLocation {
                table: table.to_owned(),
                column: "content".to_owned(),
                row_id: row_id.to_owned(),
                owner: owner.to_owned(),
            },
            plaintext,
        )),
        None => Ok(plaintext.to_owned()),
    }
}

pub async fn import_record(
    deps: &ImportDeps<'_>,
    actor: &ImportActor,
    space: &mut SpaceImport,
    record: AccountExportRecord,
    raw_line: &[u8],
) -> Result<(), ImportFailure> {
    match record {
        AccountExportRecord::BotSection {
            id,
            name,
            position,
            created_at,
        } => {
            let new_id = space.new_id(id.as_str())?;
            let mut tx =
                tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
            sqlx::query(
                r#"INSERT INTO "bot_sections" (id, "spaceId", "userId", name, position, "createdAt")
                   VALUES ($1, $2, $3, $4, $5, $6)"#,
            )
            .bind(&new_id)
            .bind(&space.space_id)
            .bind(&actor.user_id)
            .bind(&name)
            .bind(position as i32)
            .bind(ts(&created_at))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        }
        AccountExportRecord::Bot {
            id,
            name,
            description,
            instructions,
            color,
            avatar_set,
            notify_on_finish,
            pinned,
            position,
            section_id,
            archived_at,
            parent_bot_id,
            memory_scope,
            voice_id,
            auto_speak,
            model_provider,
            model_id,
            thinking_level,
            disabled_builtin_tools,
            team_chat_ambient_enabled,
            team_chat_rules,
            cross_space_communication,
            daily_check_ins,
            fleet_management,
            reply_mode,
            conversation_mode,
            created_at,
        } => {
            super::records_more::import_bot(
                deps,
                actor,
                space,
                super::records_more::BotRecord {
                    id: String::from(id),
                    name,
                    description,
                    instructions,
                    color,
                    avatar_set,
                    notify_on_finish,
                    pinned,
                    position,
                    section_id: section_id.map(|v| v.as_str().to_owned()),
                    archived_at,
                    parent_bot_id: parent_bot_id.map(|v| v.as_str().to_owned()),
                    memory_scope,
                    voice_id,
                    auto_speak,
                    model_provider,
                    model_id,
                    thinking_level,
                    disabled_builtin_tools,
                    team_chat_ambient_enabled,
                    team_chat_rules,
                    cross_space_communication,
                    daily_check_ins,
                    fleet_management,
                    reply_mode,
                    conversation_mode,
                    created_at,
                },
            )
            .await
        }
        AccountExportRecord::ChatGroup {
            id,
            name,
            pinned,
            section_id,
            archived_at,
            bot_ids,
            created_at,
        } => {
            super::records_more::import_chat_group(
                deps,
                actor,
                space,
                id.as_str(),
                name,
                pinned,
                section_id.map(|v| v.as_str().to_owned()),
                archived_at,
                bot_ids.into_iter().map(|b| b.as_str().to_owned()).collect(),
                created_at,
            )
            .await
        }
        AccountExportRecord::Thread {
            id,
            bot_id,
            group_id,
            helper_bot_id: _,
            member_bot_id,
            member_bot_name: _,
            history_compacted_up_to_seq,
            history_compaction_summary,
            created_at,
        } => {
            super::records_more::import_thread(
                deps,
                actor,
                space,
                super::records_more::ThreadRecord {
                    id: String::from(id),
                    bot_id: bot_id.map(|v| v.as_str().to_owned()),
                    group_id: group_id.map(|v| v.as_str().to_owned()),
                    member_bot_id: member_bot_id.map(|v| v.as_str().to_owned()),
                    history_compacted_up_to_seq,
                    history_compaction_summary,
                    created_at,
                },
            )
            .await
        }
        AccountExportRecord::Message {
            id,
            thread_id,
            seq,
            ..
        } => super::messages::spool_message(space, id.as_str(), thread_id.as_str(), seq, raw_line),
        AccountExportRecord::Page {
            id,
            bot_id,
            group_id,
            title,
            icon,
            icon_color,
            pinned_at,
            current_version,
            created_at,
            updated_at,
        } => {
            super::records_more::import_page(
                deps,
                actor,
                space,
                id.as_str(),
                bot_id.map(|v| v.as_str().to_owned()),
                group_id.map(|v| v.as_str().to_owned()),
                title,
                icon,
                icon_color,
                pinned_at,
                current_version,
                created_at,
                updated_at,
            )
            .await
        }
        AccountExportRecord::PageVersion {
            id,
            page_id,
            version,
            title,
            source,
            created_at,
        } => {
            super::records_more::import_page_version(
                deps,
                actor,
                space,
                id.as_str(),
                page_id.as_str(),
                version,
                title,
                source,
                created_at,
            )
            .await
        }
        AccountExportRecord::Artifact {
            id,
            bot_id,
            group_id,
            name,
            description,
            mime_type,
            root_artifact_id,
            version,
            standalone,
            created_at,
            ..
        } => {
            let new_id = space.new_id(id.as_str())?;
            let bot_ref = match &bot_id {
                Some(old) => Some(space.bots.get(old.as_str()).map(|bot| bot.id.clone())),
                None => None,
            };
            let pending = PendingArtifact {
                source_id: id.as_str().to_owned(),
                new_id,
                bot_id: bot_ref.flatten(),
                group_id: space.optional(group_id.as_ref().map(|v| v.as_str())),
                name,
                description,
                mime_type,
                root_artifact_id: match &root_artifact_id {
                    Some(old) => Some(space.mapped(old.as_str())?),
                    None => None,
                },
                version,
                standalone: standalone.unwrap_or(false),
                created_at,
                stored: None,
            };
            let index = space.artifacts.len();
            space.artifact_index.insert(id.as_str().to_owned(), index);
            space.artifacts.push(pending);
            Ok(())
        }
        AccountExportRecord::MemoryDocument {
            id,
            bot_id,
            scope,
            path,
            content,
            revision,
            created_at,
            updated_at,
        } => {
            import_memory_document(
                deps,
                actor,
                space,
                id.as_str(),
                bot_id.map(|v| v.as_str().to_owned()),
                scope,
                path,
                content,
                revision,
                created_at,
                updated_at,
            )
            .await
        }
        AccountExportRecord::MemoryRevision {
            id,
            document_id,
            revision,
            content,
            source_thread_id,
            created_at,
        } => {
            let document = space.mapped(document_id.as_str())?;
            let new_id = space.new_id(id.as_str())?;
            let source_thread = space.optional(source_thread_id.as_ref().map(|v| v.as_str()));
            let sealed = seal_memory(
                deps,
                &space.space_id.clone(),
                "memory_revisions",
                &new_id,
                &document,
                &content,
            )
            .await?;
            let mut tx =
                tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
            sqlx::query(
                r#"INSERT INTO "memory_revisions"
                   (id, "documentId", revision, content, "sourceThreadId", "createdAt")
                   VALUES ($1, $2, $3, $4, $5, $6)"#,
            )
            .bind(&new_id)
            .bind(&document)
            .bind(revision as i32)
            .bind(sealed)
            .bind(source_thread)
            .bind(ts(&created_at))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        }
        AccountExportRecord::MemberMemoryDocument {
            id,
            bot_id,
            path,
            content,
            revision,
            created_at,
            updated_at,
            ..
        } => {
            import_member_memory_document(
                deps,
                actor,
                space,
                id.as_str(),
                bot_id.as_str(),
                path,
                content,
                revision,
                created_at,
                updated_at,
            )
            .await
        }
        AccountExportRecord::MemberMemoryRevision {
            id,
            document_id,
            revision,
            content,
            source_thread_id,
            created_at,
        } => {
            if space.left_out.contains(document_id.as_str()) {
                return space.leave_out(id.as_str());
            }
            let document = space.mapped(document_id.as_str())?;
            let new_id = space.new_id(id.as_str())?;
            let source_thread = space.optional(source_thread_id.as_ref().map(|v| v.as_str()));
            let sealed = seal_memory(
                deps,
                &space.space_id.clone(),
                "member_memory_revisions",
                &new_id,
                &document,
                &content,
            )
            .await?;
            let mut tx =
                tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
            sqlx::query(
                r#"INSERT INTO "member_memory_revisions"
                   (id, "documentId", revision, content, "sourceThreadId", "createdAt")
                   VALUES ($1, $2, $3, $4, $5, $6)"#,
            )
            .bind(&new_id)
            .bind(&document)
            .bind(revision as i32)
            .bind(sealed)
            .bind(source_thread)
            .bind(ts(&created_at))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        }
        AccountExportRecord::Routine {
            id,
            bot_id,
            thread_id,
            name,
            prompt,
            crons,
            timezone,
            notify,
            in_chat,
            message_provider,
            event_filters,
            model_provider,
            model_id,
            thinking_level,
            watch,
            ends_at,
            created_at,
            ..
        } => {
            import_routine(
                deps,
                actor,
                space,
                RoutineRecord {
                    id: String::from(id),
                    bot_id: String::from(bot_id),
                    thread_id: thread_id.map(|v| v.as_str().to_owned()),
                    name,
                    prompt,
                    crons,
                    timezone,
                    notify,
                    in_chat,
                    message_provider,
                    event_filters,
                    model_provider,
                    model_id,
                    thinking_level,
                    watch,
                    ends_at,
                    created_at,
                },
            )
            .await
        }
        AccountExportRecord::ScratchpadItem {
            id,
            bot_id,
            title,
            status,
            notes,
            created_at,
            updated_at,
        } => {
            let bot = space.mapped(bot_id.as_str())?;
            let new_id = space.new_id(id.as_str())?;
            let mut tx =
                tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
            sqlx::query(
                r#"INSERT INTO "scratchpad_items"
                   (id, "spaceId", "botId", title, status, notes, "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"#,
            )
            .bind(&new_id)
            .bind(&space.space_id)
            .bind(bot)
            .bind(title)
            .bind(status)
            .bind(notes)
            .bind(ts(&created_at))
            .bind(ts(&updated_at))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        }
        AccountExportRecord::AgentSkill {
            id,
            name,
            description,
            content,
            files,
            created_at,
        } => {
            let new_id = space.new_id(id.as_str())?;
            let mut tx =
                tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
            sqlx::query(
                r#"INSERT INTO "agent_skills"
                   (id, "spaceId", "userId", name, description, content, files, source, "allSpaces", "createdAt")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, 'user', false, $8)"#,
            )
            .bind(&new_id)
            .bind(&space.space_id)
            .bind(&actor.user_id)
            .bind(&name)
            .bind(&description)
            .bind(&content)
            .bind(files)
            .bind(ts(&created_at))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        }
        AccountExportRecord::Board {
            id,
            name,
            ticket_prefix,
        } => {
            if space.board_id.is_some() || space.taken(id.as_str()) {
                return Err(unreadable());
            }
            let new_id = space.new_id(id.as_str())?;
            let mut tx =
                tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
            sqlx::query(
                r#"INSERT INTO "boards" (id, "spaceId", name, "ticketPrefix")
                   VALUES ($1, $2, $3, $4)"#,
            )
            .bind(&new_id)
            .bind(&space.space_id)
            .bind(&name)
            .bind(&ticket_prefix)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            space.board_id = Some(new_id);
            Ok(())
        }
        AccountExportRecord::Ticket {
            id,
            number,
            title,
            description,
            status,
            priority,
            assignee_bot_id,
            created_by_bot_id,
            created_by_exporter,
            created_at,
            updated_at,
            completed_at,
            archived_at,
        } => {
            let Some(board_id) = space.board_id.clone() else {
                return Err(missing());
            };
            space.max_ticket_number = space.max_ticket_number.max(number);
            let new_id = space.new_id(id.as_str())?;
            let assignee = space.optional(assignee_bot_id.as_ref().map(|v| v.as_str()));
            let created_by_bot = space.optional(created_by_bot_id.as_ref().map(|v| v.as_str()));
            let archived = archived_at.flatten();
            let mut tx =
                tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
            sqlx::query(
                r#"INSERT INTO "tickets"
                   (id, "boardId", number, title, description, status, priority,
                    "assigneeBotId", "createdByBotId", "createdByUserId",
                    "createdAt", "updatedAt", "completedAt", "archivedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)"#,
            )
            .bind(&new_id)
            .bind(board_id)
            .bind(number as i32)
            .bind(&title)
            .bind(description)
            .bind(&status)
            .bind(priority)
            .bind(assignee)
            .bind(created_by_bot)
            .bind(if created_by_exporter {
                Some(actor.user_id.clone())
            } else {
                None
            })
            .bind(ts(&created_at))
            .bind(ts(&updated_at))
            .bind(ts_opt(&completed_at))
            .bind(ts_opt(&archived))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        }
        AccountExportRecord::TicketComment {
            id,
            ticket_id,
            author_bot_id,
            authored_by_exporter,
            body,
            created_at,
        } => {
            let ticket = space.mapped(ticket_id.as_str())?;
            let new_id = space.new_id(id.as_str())?;
            let author_bot = space.optional(author_bot_id.as_ref().map(|v| v.as_str()));
            let mut tx =
                tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
            sqlx::query(
                r#"INSERT INTO "ticket_comments"
                   (id, "ticketId", "authorBotId", "authorUserId", body, "createdAt")
                   VALUES ($1, $2, $3, $4, $5, $6)"#,
            )
            .bind(&new_id)
            .bind(ticket)
            .bind(author_bot)
            .bind(if authored_by_exporter {
                Some(actor.user_id.clone())
            } else {
                None
            })
            .bind(&body)
            .bind(ts(&created_at))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn import_memory_document(
    deps: &ImportDeps<'_>,
    actor: &ImportActor,
    space: &mut SpaceImport,
    id: &str,
    bot_id: Option<String>,
    scope: String,
    path: String,
    content: String,
    revision: i64,
    created_at: IsoDate,
    updated_at: IsoDate,
) -> Result<(), ImportFailure> {
    let bot = match &bot_id {
        Some(old) => Some(space.mapped(old.as_str())?),
        None => None,
    };
    let (space_id, user_id) = (space.space_id.clone(), actor.user_id.clone());
    let mut tx = tenant_write(deps.pool, &space_id, &user_id).await?;
    let existing: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM "memory_documents"
           WHERE "spaceId" = $1 AND "userId" = $2 AND scope = $3
             AND "botId" IS NOT DISTINCT FROM $4 AND path = $5
           LIMIT 1"#,
    )
    .bind(&space_id)
    .bind(&user_id)
    .bind(&scope)
    .bind(&bot)
    .bind(&path)
    .fetch_optional(&mut *tx)
    .await?;
    let document_id = match existing {
        Some(existing_id) => {
            if space.taken(id) {
                return Err(unreadable());
            }
            space.ids.insert(id.to_owned(), existing_id.clone());
            let sealed = seal_memory(
                deps,
                &space_id,
                "memory_documents",
                &existing_id,
                &user_id,
                &content,
            )
            .await?;
            sqlx::query(
                r#"UPDATE "memory_documents"
                   SET content = $2, revision = $3, "createdAt" = $4, "updatedAt" = $5
                   WHERE id = $1"#,
            )
            .bind(&existing_id)
            .bind(sealed)
            .bind(revision as i32)
            .bind(ts(&created_at))
            .bind(ts(&updated_at))
            .execute(&mut *tx)
            .await?;
            existing_id
        }
        None => {
            let new_id = space.new_id(id)?;
            let sealed = seal_memory(
                deps,
                &space_id,
                "memory_documents",
                &new_id,
                &user_id,
                &content,
            )
            .await?;
            sqlx::query(
                r#"INSERT INTO "memory_documents"
                   (id, "spaceId", "userId", "botId", scope, path, content, revision, "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"#,
            )
            .bind(&new_id)
            .bind(&space_id)
            .bind(&user_id)
            .bind(&bot)
            .bind(&scope)
            .bind(&path)
            .bind(sealed)
            .bind(revision as i32)
            .bind(ts(&created_at))
            .bind(ts(&updated_at))
            .execute(&mut *tx)
            .await?;
            new_id
        }
    };
    let _ = document_id;
    tx.commit().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn import_member_memory_document(
    deps: &ImportDeps<'_>,
    actor: &ImportActor,
    space: &mut SpaceImport,
    id: &str,
    bot_id: &str,
    path: String,
    content: String,
    revision: i64,
    created_at: IsoDate,
    updated_at: IsoDate,
) -> Result<(), ImportFailure> {
    let Some(bot) = space.bots.get(bot_id).map(|bot| bot.id.clone()) else {
        return space.leave_out(id);
    };
    let new_id = space.new_id(id)?;
    let (space_id, user_id) = (space.space_id.clone(), actor.user_id.clone());
    let sealed = seal_memory(
        deps,
        &space_id,
        "member_memory_documents",
        &new_id,
        &bot,
        &content,
    )
    .await?;
    let mut tx = tenant_write(deps.pool, &space_id, &user_id).await?;
    sqlx::query(
        r#"INSERT INTO "member_memory_documents"
           (id, "spaceId", "botId", "memberUserId", path, content, revision, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#,
    )
    .bind(&new_id)
    .bind(&space_id)
    .bind(bot)
    .bind(&user_id)
    .bind(&path)
    .bind(sealed)
    .bind(revision as i32)
    .bind(ts(&created_at))
    .bind(ts(&updated_at))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

struct RoutineRecord {
    id: String,
    bot_id: String,
    thread_id: Option<String>,
    name: String,
    prompt: String,
    crons: Vec<String>,
    timezone: String,
    notify: bool,
    in_chat: bool,
    message_provider: Option<String>,
    event_filters: serde_json::Value,
    model_provider: Option<String>,
    model_id: Option<String>,
    thinking_level: Option<String>,
    watch: Option<serde_json::Value>,
    ends_at: Option<IsoDate>,
    created_at: IsoDate,
}

/// S10: routines land paused, never in chat without a
/// provider to answer through.
async fn import_routine(
    deps: &ImportDeps<'_>,
    actor: &ImportActor,
    space: &mut SpaceImport,
    record: RoutineRecord,
) -> Result<(), ImportFailure> {
    let bot = space.mapped(&record.bot_id)?;
    let new_id = space.new_id(&record.id)?;
    let thread = space.optional(record.thread_id.as_deref());
    let (pin_provider, pin_model, pin_thinking) = carried_pin(
        &record.model_provider,
        &record.model_id,
        &record.thinking_level,
    );
    let filters = record.event_filters.as_object();
    let mut kept = serde_json::Map::new();
    if record.message_provider.is_some()
        && let Some(chat) = filters.and_then(|fields| fields.get("chat"))
    {
        kept.insert("chat".to_owned(), chat.clone());
    }
    if record.watch.is_some()
        && let Some(watch) = filters.and_then(|fields| fields.get("watch"))
    {
        kept.insert("watch".to_owned(), watch.clone());
    }
    let in_chat = record.in_chat && record.watch.is_none();
    let mut tx = tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
    sqlx::query(
        r#"INSERT INTO "routines"
           (id, "spaceId", "botId", "userId", "threadId", name, prompt, crons, timezone,
            active, "inChat", "messageProvider", "eventFilters", watch, "endsAt",
            notify, "modelProvider", "modelId", "thinkingLevel", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, false, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $19)"#,
    )
    .bind(&new_id)
    .bind(&space.space_id)
    .bind(bot)
    .bind(&actor.user_id)
    .bind(thread)
    .bind(&record.name)
    .bind(&record.prompt)
    .bind(&record.crons)
    .bind(&record.timezone)
    .bind(in_chat)
    .bind(&record.message_provider)
    .bind(serde_json::Value::Object(kept))
    .bind(record.watch.clone())
    .bind(ts_opt(&record.ends_at))
    .bind(record.notify)
    .bind(pin_provider)
    .bind(pin_model)
    .bind(pin_thinking)
    .bind(ts(&record.created_at))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

