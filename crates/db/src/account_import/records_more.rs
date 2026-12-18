//! Bots, groups, threads and pages (S4, S6, S7): the
//! records whose creation runs through other services
//! (the normal bot creation, the page checker). Split
//! from `records.rs` for the file-size ratchet; TS
//! sources are the matching `import*` functions in
//! `account-import.ts`.

use rakazo_contracts::bots_avatar::{BotAvatarSet, resolve_bot_avatar_set};
use rakazo_contracts::ids::IsoDate;

use super::records::{carried_pin, organic_avatar_family, ts, ts_opt};
use super::{
    BotCreate, BotRef, ImportActor, ImportDeps, ImportFailure, SpaceImport, missing,
    tenant_write, unreadable,
};

pub(super) struct BotRecord {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) description: String,
    pub(super) instructions: String,
    pub(super) color: String,
    pub(super) avatar_set: String,
    pub(super) notify_on_finish: bool,
    pub(super) pinned: bool,
    pub(super) position: i64,
    pub(super) section_id: Option<String>,
    pub(super) archived_at: Option<IsoDate>,
    pub(super) parent_bot_id: Option<String>,
    pub(super) memory_scope: Option<String>,
    pub(super) voice_id: Option<String>,
    pub(super) auto_speak: bool,
    pub(super) model_provider: Option<String>,
    pub(super) model_id: Option<String>,
    pub(super) thinking_level: Option<String>,
    pub(super) disabled_builtin_tools: Vec<String>,
    pub(super) team_chat_ambient_enabled: bool,
    pub(super) team_chat_rules: String,
    pub(super) cross_space_communication: bool,
    pub(super) daily_check_ins: bool,
    pub(super) fleet_management: bool,
    pub(super) reply_mode: String,
    pub(super) conversation_mode: Option<String>,
    pub(super) created_at: IsoDate,
}

/// S4: the bot is made by the normal creation, then the
/// archive's fields are seeded onto the row.
pub(super) async fn import_bot(
    deps: &ImportDeps<'_>,
    actor: &ImportActor,
    space: &mut SpaceImport,
    record: BotRecord,
) -> Result<(), ImportFailure> {
    let (pin_provider, pin_model, pin_thinking) = carried_pin(
        &record.model_provider,
        &record.model_id,
        &record.thinking_level,
    );
    let created = deps
        .bots
        .create_bot(
            actor,
            &space.space_id.clone(),
            &BotCreate {
                name: record.name.clone(),
                description: record.description.clone(),
                instructions: record.instructions.clone(),
                notify_on_finish: record.notify_on_finish,
                fleet_management: Some(record.fleet_management),
                color: Some(record.color.clone()),
                avatar_set: Some(match resolve_bot_avatar_set(Some(&record.avatar_set)) {
                    BotAvatarSet::Rakazo => "rakazo",
                    BotAvatarSet::Organic => "organic",
                }
                .to_owned()),
                avatar_family: organic_avatar_family(&record.id),
                disabled_builtin_tools: record.disabled_builtin_tools.clone(),
            },
        )
        .await?;
    if space.taken(&record.id) {
        return Err(unreadable());
    }
    space.ids.insert(record.id.clone(), created.id.clone());
    let section = space.optional(record.section_id.as_deref());
    let mut tx = tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
    sqlx::query(
        r#"UPDATE "bots" SET
             "pinned" = $2, "position" = $3, "sectionId" = $4, "archivedAt" = $5,
             "memoryScope" = $6, "voiceId" = $7, "autoSpeak" = $8,
             "modelProvider" = $9, "modelId" = $10, "thinkingLevel" = $11,
             "teamChatAmbientEnabled" = $12, "teamChatRules" = $13,
             "crossSpaceCommunication" = $14, "dailyCheckIns" = $15,
             "replyMode" = $16, "createdAt" = $17, "disabledBuiltinTools" = $18
           WHERE id = $1"#,
    )
    .bind(&created.id)
    .bind(record.pinned)
    .bind(record.position as i32)
    .bind(section)
    .bind(ts_opt(&record.archived_at))
    .bind(&record.memory_scope)
    .bind(&record.voice_id)
    .bind(record.auto_speak)
    .bind(&pin_provider)
    .bind(&pin_model)
    .bind(&pin_thinking)
    .bind(record.team_chat_ambient_enabled)
    .bind(&record.team_chat_rules)
    .bind(record.cross_space_communication)
    .bind(record.daily_check_ins)
    .bind(&record.reply_mode)
    .bind(ts(&record.created_at))
    .bind(&record.disabled_builtin_tools)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if record.conversation_mode.as_deref() == Some("private") {
        space.private_bots.push(created.id.clone());
    }
    if let Some(parent) = &record.parent_bot_id {
        space
            .parent_links
            .push((created.id.clone(), parent.clone()));
    }
    space.bots.insert(
        record.id.clone(),
        BotRef {
            id: created.id,
            thread_id: created.thread_id,
            home_key: created.home_key,
            directory: created.directory,
        },
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn import_chat_group(
    deps: &ImportDeps<'_>,
    actor: &ImportActor,
    space: &mut SpaceImport,
    id: &str,
    name: String,
    pinned: bool,
    section_id: Option<String>,
    archived_at: Option<IsoDate>,
    bot_ids: Vec<String>,
    created_at: IsoDate,
) -> Result<(), ImportFailure> {
    let group_id = space.new_id(id)?;
    let section = space.optional(section_id.as_deref());
    let mut tx = tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
    sqlx::query(
        r#"INSERT INTO "chat_groups"
           (id, "spaceId", "userId", name, pinned, "sectionId", "archivedAt", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"#,
    )
    .bind(&group_id)
    .bind(&space.space_id)
    .bind(&actor.user_id)
    .bind(&name)
    .bind(pinned)
    .bind(section)
    .bind(ts_opt(&archived_at))
    .bind(ts(&created_at))
    .execute(&mut *tx)
    .await?;
    let mut seen: Vec<String> = Vec::new();
    for old in &bot_ids {
        if let Some(bot) = space.ids.get(old) {
            if seen.contains(bot) {
                continue;
            }
            seen.push(bot.clone());
            sqlx::query(
                r#"INSERT INTO "chat_group_members" (id, "groupId", "botId", "createdAt")
                   VALUES ($1, $2, $3, $4)"#,
            )
            .bind(crate::chat_blocks::new_id(""))
            .bind(&group_id)
            .bind(bot)
            .bind(ts(&created_at))
            .execute(&mut *tx)
            .await?;
        }
    }
    let thread_id = crate::chat_blocks::new_id("");
    sqlx::query(
        r#"INSERT INTO "threads" (id, "spaceId", "groupId", "userId")
           VALUES ($1, $2, $3, $4)"#,
    )
    .bind(&thread_id)
    .bind(&space.space_id)
    .bind(&group_id)
    .bind(&actor.user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    space.group_threads.insert(id.to_owned(), thread_id);
    Ok(())
}

pub(super) struct ThreadRecord {
    pub(super) id: String,
    pub(super) bot_id: Option<String>,
    pub(super) group_id: Option<String>,
    pub(super) member_bot_id: Option<String>,
    pub(super) history_compacted_up_to_seq: Option<i64>,
    pub(super) history_compaction_summary: Option<String>,
    pub(super) created_at: IsoDate,
}

/// S6: a thread the archive carries is filled onto the
/// thread creation made for it; unmapped threads (a
/// helper's, another member's) are left out with their
/// messages.
pub(super) async fn import_thread(
    deps: &ImportDeps<'_>,
    actor: &ImportActor,
    space: &mut SpaceImport,
    record: ThreadRecord,
) -> Result<(), ImportFailure> {
    let existing: Option<String> = match (&record.bot_id, &record.group_id) {
        (Some(bot), _) => space.bots.get(bot).map(|bot| bot.thread_id.clone()),
        (None, Some(group)) => space.group_threads.get(group).cloned(),
        (None, None) => None,
    };
    let Some(thread_id) = existing else {
        return space.leave_out(&record.id);
    };
    if record.member_bot_id.is_some() && space.taken(&record.id) {
        return Err(unreadable());
    }
    if space.thread_seqs.contains_key(&record.id) {
        return Err(missing());
    }
    if space.taken(&record.id) {
        // The thread's own id was minted with its bot or
        // group; only the member thread's is fresh here.
        if record.member_bot_id.is_none() {
            return Err(unreadable());
        }
    } else {
        space.ids.insert(record.id.clone(), thread_id.clone());
    }
    space.thread_seqs.insert(record.id.clone(), -1);
    let mut tx = tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
    sqlx::query(
        r#"UPDATE "threads" SET
             "historyCompactedUpToSeq" = $2, "historyCompactionSummary" = $3, "createdAt" = $4
           WHERE id = $1"#,
    )
    .bind(&thread_id)
    .bind(record.history_compacted_up_to_seq.map(|seq| seq as i32))
    .bind(&record.history_compaction_summary)
    .bind(ts(&record.created_at))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// TS `isPageIcon`: the generated name list (page-kit
/// icon-names.ts), space-joined.
const PAGE_ICONS: &str = "activity arrow-left arrow-right arrow-up-right banknote bed bell bike book-open bot briefcase building-2 bus cake calendar calendar-check camera car chart-column chart-line chart-pie check chevron-right circle-alert circle-check circle-help circle-x clipboard-list clock cloud cloud-rain cloud-snow cloud-sun code coffee coins compass cooking-pot credit-card database download droplet dumbbell external-link file file-text film flag folder gift globe graduation-cap handshake heart heart-pulse hospital hotel hourglass house image info key landmark laptop leaf lightbulb link list-checks lock luggage mail map map-pin message-circle monitor moon mountain music newspaper package pencil percent phone pill pizza plane plus receipt refresh-cw rocket route salad search send server settings share-2 shield-check ship shopping-bag shopping-cart smartphone snowflake sparkles star stethoscope store string sun tag target tent thermometer thumbs-up ticket timer train-front trash-2 tree-pine trending-down trending-up triangle-alert trophy truck umbrella user user-plus users utensils video wallet wifi wind wine wrench x zap";

fn is_page_icon(value: &str) -> bool {
    PAGE_ICONS.split(' ').any(|icon| icon == value)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn import_page(
    deps: &ImportDeps<'_>,
    actor: &ImportActor,
    space: &mut SpaceImport,
    id: &str,
    bot_id: Option<String>,
    group_id: Option<String>,
    title: String,
    icon: Option<Option<String>>,
    icon_color: Option<Option<String>>,
    pinned_at: Option<IsoDate>,
    current_version: i64,
    created_at: IsoDate,
    updated_at: IsoDate,
) -> Result<(), ImportFailure> {
    space.page_versions.insert(id.to_owned(), 0);
    let new_id = space.new_id(id)?;
    let bot = space.optional(bot_id.as_deref());
    let group = space.optional(group_id.as_deref());
    let icon = icon.flatten().filter(|icon| is_page_icon(icon));
    let icon_color = icon_color.flatten();
    let (space_id, user_id) = (space.space_id.clone(), actor.user_id.clone());
    let mut tx = tenant_write(deps.pool, &space_id, &user_id).await?;
    sqlx::query(
        r#"INSERT INTO "pages"
           (id, "spaceId", "userId", "botId", "groupId", title, icon, "iconColor",
            "currentVersion", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)"#,
    )
    .bind(&new_id)
    .bind(&space_id)
    .bind(&user_id)
    .bind(bot)
    .bind(group)
    .bind(&title)
    .bind(icon)
    .bind(icon_color)
    .bind(current_version as i32)
    .bind(ts(&created_at))
    .bind(ts(&updated_at))
    .execute(&mut *tx)
    .await?;
    if let Some(pinned) = &pinned_at {
        let last: Option<i32> = sqlx::query_scalar(
            r#"SELECT MAX(position) FROM "sidebar_pins" WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&space_id)
        .bind(&user_id)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            r#"INSERT INTO "sidebar_pins" ("spaceId", "userId", "pageId", position, "createdAt")
               VALUES ($1, $2, $3, $4, $5)"#,
        )
        .bind(&space_id)
        .bind(&user_id)
        .bind(&new_id)
        .bind(last.map_or(0, |last| last + 1))
        .bind(ts(pinned))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn import_page_version(
    deps: &ImportDeps<'_>,
    actor: &ImportActor,
    space: &mut SpaceImport,
    id: &str,
    page_id: &str,
    version: i64,
    title: String,
    source: String,
    created_at: IsoDate,
) -> Result<(), ImportFailure> {
    let Some(newest) = space.page_versions.get(page_id).copied() else {
        return Err(missing());
    };
    let page = space.mapped(page_id)?;
    let key = format!("{page_id}@{version}");
    if !space.seen_page_versions.insert(key) {
        return Err(unreadable());
    }
    if version > newest {
        space.page_versions.insert(page_id.to_owned(), version);
    }
    let new_id = space.new_id(id)?;
    let (code, abilities) = deps.pages.check(&source);
    let mut tx = tenant_write(deps.pool, &space.space_id.clone(), &actor.user_id).await?;
    sqlx::query(
        r#"INSERT INTO "page_versions"
           (id, "pageId", version, title, source, code, abilities, "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"#,
    )
    .bind(&new_id)
    .bind(&page)
    .bind(version as i32)
    .bind(&title)
    .bind(&source)
    .bind(&code)
    .bind(&abilities)
    .bind(ts(&created_at))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

