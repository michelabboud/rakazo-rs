//! Group read rows (ORG-9 step 1, split from
//! `groups.rs` at the 1000-line ratchet): the two-query
//! reader behind list, listArchived, get and the
//! create/update readbacks. TS source:
//! `packages/db/src/spaces/groups.ts` readers and
//! `packages/db/src/threads/thread-listing.ts`.

use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{PgConnection, Row};

use crate::groups::{GroupError, GroupResult};

/// One member as the group readers answer it (G6): the
/// bot's display fields and its primary active-run
/// status. `archived` rides along for the Archived
/// filter's active count.
#[derive(Clone, Debug)]
pub struct GroupMemberRow {
    pub bot_id: String,
    pub name: String,
    pub color: String,
    pub avatar_set: Option<String>,
    pub status: String,
    pub archived: bool,
}

/// One group as `list`, `listArchived`, `get`, `create`,
/// `duplicate` and `update` answer it (G5, TS `Group`).
#[derive(Clone, Debug)]
pub struct GroupRow {
    pub id: String,
    pub space_id: String,
    pub name: String,
    pub pinned: bool,
    pub section_id: Option<String>,
    pub archived_at: Option<DateTime<Utc>>,
    pub members: Vec<GroupMemberRow>,
    pub thread_id: String,
    pub preview: String,
    pub unread: bool,
    pub snoozed_until: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

/// Which groups a read returns (plan step 1).
#[derive(Clone, Debug)]
pub enum GroupFilter {
    /// Open groups with at least two active members (G8).
    Open,
    /// Archived groups and bot-shrunken groups (G9).
    Archived,
    /// One group by id, as `get` admits it (G10).
    One(String),
}

/// The send keyring from the environment (mirrors the
/// store's `configured_send_keyring`): sealed previews
/// open through it; without it plaintext still reads.
pub(crate) fn send_keyring() -> Option<std::sync::Arc<rakazo_auth::content_rows::ContentKeyRing>> {
    use rakazo_auth::content_rows::master_keys_from_env;
    let key = std::env::var_os("ENCRYPTION_KEY")?;
    let key = key.into_string().ok()?;
    if key.trim().is_empty() {
        return None;
    }
    let masters = match std::env::var_os("ENCRYPTION_MASTER_KEYS") {
        None => None,
        Some(value) => Some(value.into_string().map_err(|_| ()).ok()?),
    };
    let keys = master_keys_from_env(&|name| match name {
        "ENCRYPTION_KEY" => Some(key.clone()),
        "ENCRYPTION_MASTER_KEYS" => masters.clone(),
        _ => None,
    })
    .ok()?;
    Some(std::sync::Arc::new(
        rakazo_auth::content_rows::ContentKeyRing::new(keys),
    ))
}

/// The preview of one newest message (G7, TS
/// `previewFromBlocks`): empty for a delivery message,
/// else the first text block as one plain line. The
/// Markdown flattening uses the shipped
/// `visible_text_from_markdown` collapsed to one line;
/// TS `plainTextFromMarkdown` has no Rust port yet.
pub(crate) fn preview_from_blocks(blocks: &[serde_json::Value]) -> String {
    if blocks
        .iter()
        .any(|block| block.get("kind").and_then(serde_json::Value::as_str) == Some("delivery"))
    {
        return String::new();
    }
    let Some(text) = blocks.iter().find_map(|block| {
        block
            .get("text")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }) else {
        return String::new();
    };
    let visible = rakazo_contracts::threads::visible_text_from_markdown(&text, false);
    visible.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// TS `primaryActiveRun` over one bot's active runs in
/// newest-first order: waiting wins, then running, then
/// leased, then the newest; none is idle (G6).
fn primary_status(statuses_newest_first: &[String]) -> String {
    for wanted in ["waiting_takeover", "waiting_input", "running", "leased"] {
        if statuses_newest_first.iter().any(|s| s == wanted) {
            return wanted.to_owned();
        }
    }
    statuses_newest_first
        .first()
        .cloned()
        .unwrap_or_else(|| "idle".to_owned())
}

const STATUS_RUN_STATUSES: &[&str] = &[
    "queued",
    "leased",
    "running",
    "waiting_input",
    "waiting_takeover",
];

fn naive_to_utc(value: NaiveDateTime) -> DateTime<Utc> {
    value.and_utc()
}

/// Read groups in the plan's two-query shape (step 1):
/// one statement for the groups (with the caller's read
/// state and the newest message), one for their members
/// with statuses, so a list is two reads, not one per
/// group. The minimum-active-members and archived-list
/// membership rules filter in Rust, as TS filters after
/// its include (G8-G10).
pub async fn group_rows(
    conn: &mut PgConnection,
    space_ids: &[String],
    user_id: &str,
    filter: GroupFilter,
) -> GroupResult<Vec<GroupRow>> {
    if space_ids.is_empty() {
        return Ok(Vec::new());
    }
    let one_id = match &filter {
        GroupFilter::One(id) => Some(id.clone()),
        _ => None,
    };
    let condition = match &filter {
        GroupFilter::Open => r#"g."spaceId" = ANY($1) AND g."archivedAt" IS NULL"#,
        GroupFilter::Archived => {
            r#"g."spaceId" = ANY($1) AND (g."archivedAt" IS NOT NULL OR EXISTS (
                SELECT 1 FROM chat_group_members m
                JOIN bots b ON b.id = m."botId"
                WHERE m."groupId" = g.id AND b."archivedAt" IS NOT NULL))"#
        }
        GroupFilter::One(_) => r#"g."spaceId" = ANY($1) AND g.id = $3"#,
    };
    let sql = format!(
        r#"SELECT g.id, g."spaceId", g.name, g.pinned, g."sectionId",
                  g."archivedAt", g."createdAt", g."updatedAt",
                  t.id AS thread_id, tr.unread AS read_unread,
                  tr."snoozedUntil" AS read_snoozed,
                  lm.id AS latest_id, lm.blocks AS latest_blocks
           FROM chat_groups g
           JOIN threads t ON t."groupId" = g.id
           LEFT JOIN thread_reads tr
             ON tr."threadId" = t.id AND tr."spaceId" = t."spaceId" AND tr."userId" = $2
           LEFT JOIN LATERAL (
             SELECT m.id, m.blocks FROM messages m
             WHERE m."threadId" = t.id ORDER BY m.seq DESC LIMIT 1
           ) lm ON TRUE
           WHERE {condition}
           ORDER BY g.pinned DESC, g."updatedAt" DESC, g.id ASC"#
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(space_ids)
        .bind(user_id)
        .bind(&one_id)
        .fetch_all(&mut *conn)
        .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let group_ids: Vec<String> = rows.iter().map(|row| row.try_get("id").unwrap_or_default()).collect();

    let member_rows = match &filter {
        GroupFilter::Archived => {
            sqlx::query(
                r#"SELECT m."groupId", b.id, b.name, b.color, b."avatarSet",
                          b."archivedAt" IS NOT NULL AS bot_archived
                   FROM chat_group_members m
                   JOIN bots b ON b.id = m."botId"
                   WHERE m."groupId" = ANY($1)
                   ORDER BY m."createdAt" ASC, m."botId" ASC"#,
            )
            .bind(&group_ids)
            .fetch_all(&mut *conn)
            .await?
        }
        _ => {
            sqlx::query(
                r#"SELECT m."groupId", b.id, b.name, b.color, b."avatarSet",
                          false AS bot_archived
                   FROM chat_group_members m
                   JOIN bots b ON b.id = m."botId"
                   WHERE m."groupId" = ANY($1) AND b."archivedAt" IS NULL
                   ORDER BY m."createdAt" ASC, m."botId" ASC"#,
            )
            .bind(&group_ids)
            .fetch_all(&mut *conn)
            .await?
        }
    };
    let mut member_bots: Vec<String> = Vec::new();
    for row in &member_rows {
        let bot_id: String = row.try_get("id")?;
        if !member_bots.contains(&bot_id) {
            member_bots.push(bot_id);
        }
    }
    let status_rows = if member_bots.is_empty() {
        Vec::new()
    } else {
        sqlx::query(
            r#"SELECT "botId", status FROM runs
               WHERE "botId" = ANY($1) AND status = ANY($2) AND trigger <> ALL($3)
               ORDER BY "createdAt" DESC, id DESC"#,
        )
        .bind(&member_bots)
        .bind(STATUS_RUN_STATUSES)
        .bind(
            rakazo_core::runs::run_state::BACKGROUND_RUN_TRIGGERS
                .iter()
                .copied()
                .chain(std::iter::once(
                    rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER,
                ))
                .collect::<Vec<_>>(),
        )
        .fetch_all(&mut *conn)
        .await?
    };
    let mut statuses_by_bot: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for row in &status_rows {
        statuses_by_bot
            .entry(row.try_get("botId")?)
            .or_default()
            .push(row.try_get("status")?);
    }

    let ring = send_keyring();
    let mut out: Vec<GroupRow> = Vec::with_capacity(rows.len());
    for row in &rows {
        let group_id: String = row.try_get("id")?;
        let thread_id: String = row.try_get("thread_id")?;
        let archived_at: Option<NaiveDateTime> = row.try_get("archivedAt")?;
        let mut members: Vec<GroupMemberRow> = Vec::new();
        for member in &member_rows {
            if member.try_get::<String, _>("groupId")? != group_id {
                continue;
            }
            let bot_id: String = member.try_get("id")?;
            let raw_avatar: Option<String> = member.try_get("avatarSet")?;
            let avatar = match rakazo_contracts::bots_avatar::resolve_bot_avatar_set(
                raw_avatar.as_deref(),
            ) {
                rakazo_contracts::bots_avatar::BotAvatarSet::Organic => "organic",
                rakazo_contracts::bots_avatar::BotAvatarSet::Rakazo => "rakazo",
            };
            let statuses = statuses_by_bot.get(&bot_id).map(Vec::as_slice).unwrap_or(&[]);
            members.push(GroupMemberRow {
                bot_id,
                name: member.try_get("name")?,
                color: member.try_get("color")?,
                avatar_set: Some(avatar.to_owned()),
                status: primary_status(statuses),
                archived: member.try_get("bot_archived")?,
            });
        }
        let has_opening = matches!(filter, GroupFilter::Open | GroupFilter::One(_));
        let active_count = members.iter().filter(|m| !m.archived).count();
        let keep = if has_opening {
            archived_at.is_none() && members.len() >= rakazo_contracts::spaces::GROUP_MEMBER_MIN
        } else {
            archived_at.is_some()
                || active_count < rakazo_contracts::spaces::GROUP_MEMBER_MIN
        };
        if !keep {
            continue;
        }
        let preview = match row.try_get::<Option<serde_json::Value>, _>("latest_blocks")? {
            None => String::new(),
            Some(blocks) => {
                let location = rakazo_auth::content_crypto::ContentLocation {
                    table: "messages".to_owned(),
                    column: "blocks".to_owned(),
                    row_id: row.try_get("latest_id")?,
                    owner: thread_id.clone(),
                };
                let space_id: String = row.try_get("spaceId")?;
                match crate::content_read::open_json(
                    crate::content_read::ContentSource::Transaction(&mut *conn),
                    ring.as_deref(),
                    &space_id,
                    &location,
                    blocks,
                )
                .await
                {
                    Ok(value) => {
                        let empty: Vec<serde_json::Value> = Vec::new();
                        preview_from_blocks(value.as_array().unwrap_or(&empty))
                    }
                    Err(crate::content_read::ContentReadError::Storage) => {
                        return Err(GroupError::Database(sqlx::Error::Configuration(
                            "stored content key lookup failed".into(),
                        )));
                    }
                    Err(error) => {
                        tracing::warn!(thread_id = %thread_id, error = %error, "group preview unreadable");
                        String::new()
                    }
                }
            }
        };
        let snoozed: Option<NaiveDateTime> = row.try_get("read_snoozed")?;
        out.push(GroupRow {
            id: group_id,
            space_id: row.try_get("spaceId")?,
            name: row.try_get("name")?,
            pinned: row.try_get("pinned")?,
            section_id: row.try_get("sectionId")?,
            archived_at: archived_at.map(naive_to_utc),
            members,
            thread_id,
            preview,
            unread: row.try_get::<Option<bool>, _>("read_unread")?.unwrap_or(false),
            snoozed_until: snoozed.map(naive_to_utc),
            updated_at: naive_to_utc(row.try_get::<NaiveDateTime, _>("updatedAt")?),
            created_at: naive_to_utc(row.try_get::<NaiveDateTime, _>("createdAt")?),
        });
    }
    Ok(out)
}

/// Read back one group inside a transaction (create and
/// update readbacks): the open shape, falling back to the
/// archived list's view when a bot archived mid-flight
/// left it short of active members (TS readback returns
/// the group regardless of the count).
pub(crate) async fn read_one_group(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    group_id: &str,
) -> GroupResult<GroupRow> {
    let spaces = [space_id.to_owned()];
    let opened = group_rows(conn, &spaces, user_id, GroupFilter::One(group_id.to_owned())).await?;
    if let Some(group) = opened.into_iter().next() {
        return Ok(group);
    }
    let archived = group_rows(conn, &spaces, user_id, GroupFilter::Archived).await?;
    archived
        .into_iter()
        .find(|group| group.id == group_id)
        .ok_or(GroupError::NotFound)
}

