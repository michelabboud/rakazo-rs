//! Space navigation reads (ORG-8): the memberships of
//! `spaces/list` plus the per-space facts, sections and
//! channels it joins. TS sources:
//! `apps/api/src/routes/spaces.ts` (`memberSpaceNavigation`),
//! `packages/db/src/spaces/spaces.ts` (`homeOrganizationId`
//! lives in `organizations.rs`),
//! `packages/db/src/spaces/external-conversations.ts`
//! (`listForSpaces`, carried here because MSG-26 has no
//! Rust read yet), `apps/api/src/account/first-bot.ts`
//! (`hasChatHistory`).

use std::collections::HashMap;

use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{PgConnection, Row};

/// One listed space's membership row (N1/N2).
#[derive(Clone, Debug)]
pub struct MembershipRow {
    pub space_id: String,
    pub role: String,
    pub name: String,
    pub is_default: bool,
    pub deleting_at: Option<DateTime<Utc>>,
    pub paused_at: Option<DateTime<Utc>>,
}

/// The five facts of N6 for one space.
#[derive(Clone, Copy, Debug, Default)]
pub struct SpaceFacts {
    pub bot_count: i64,
    pub has_group: bool,
    pub has_deletion: bool,
    pub member_count: i64,
    pub has_guests: bool,
}

impl SpaceFacts {
    /// Any bot or group (archived or not, whoever made it)
    /// or a deletion row counts as content.
    pub fn has_content(&self) -> bool {
        self.bot_count > 0 || self.has_group || self.has_deletion
    }
}

fn iso_of(value: DateTime<Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn naive_to_utc(value: NaiveDateTime) -> DateTime<Utc> {
    value.and_utc()
}

/// Memberships of the caller in the home organization,
/// plus every membership where their member role in that
/// organization is exactly `guest` (N1). Order:
/// membership `createdAt`, then space id.
pub async fn memberships(
    conn: &mut PgConnection,
    user_id: &str,
    organization_id: &str,
) -> Result<Vec<MembershipRow>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT sm."spaceId" AS space_id, sm.role AS role, s.name AS name,
                  s."isDefault" AS is_default, s."deletingAt" AS deleting_at,
                  s."pausedAt" AS paused_at
             FROM space_members sm
             JOIN spaces s ON s.id = sm."spaceId"
             JOIN member m ON m."organizationId" = sm."organizationId"
                            AND m."userId" = sm."userId"
            WHERE sm."userId" = $1
              AND (sm."organizationId" = $2 OR m.role = 'guest')
            ORDER BY sm."createdAt" ASC, sm."spaceId" ASC"#,
    )
    .bind(user_id)
    .bind(organization_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let naive_received = |name: &str| -> Result<Option<DateTime<Utc>>, sqlx::Error> {
            let value: Option<NaiveDateTime> = row.try_get(name)?;
            Ok(value.map(naive_to_utc))
        };
        out.push(MembershipRow {
            space_id: row.try_get("space_id")?,
            role: row.try_get("role")?,
            name: row.try_get("name")?,
            is_default: row.try_get("is_default")?,
            deleting_at: naive_received("deleting_at")?,
            paused_at: naive_received("paused_at")?,
        });
    }
    Ok(out)
}

/// The N6 facts of every listed space in one statement.
pub async fn facts(
    conn: &mut PgConnection,
    space_ids: &[String],
) -> Result<HashMap<String, SpaceFacts>, sqlx::Error> {
    let mut out = HashMap::new();
    if space_ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        r#"SELECT x.id AS space_id,
                  (SELECT count(*) FROM bots WHERE "spaceId" = x.id) AS bot_count,
                  EXISTS (SELECT 1 FROM chat_groups WHERE "spaceId" = x.id) AS has_group,
                  EXISTS (SELECT 1 FROM bot_deletions WHERE "spaceId" = x.id) AS has_deletion,
                  (SELECT count(*) FROM space_members WHERE "spaceId" = x.id) AS member_count,
                  EXISTS (SELECT 1 FROM space_members sm
                            JOIN member m ON m."organizationId" = sm."organizationId"
                                         AND m."userId" = sm."userId"
                           WHERE sm."spaceId" = x.id AND m.role = 'guest') AS has_guests
             FROM unnest($1::text[]) AS x(id)"#,
    )
    .bind(space_ids)
    .fetch_all(&mut *conn)
    .await?;
    for row in &rows {
        out.insert(
            row.try_get::<String, _>("space_id")?,
            SpaceFacts {
                bot_count: row.try_get("bot_count")?,
                has_group: row.try_get("has_group")?,
                has_deletion: row.try_get("has_deletion")?,
                member_count: row.try_get("member_count")?,
                has_guests: row.try_get("has_guests")?,
            },
        );
    }
    Ok(out)
}

/// Bot sections of the listed spaces, each space's in
/// `position`, `createdAt` order (N11).
pub async fn sections(
    conn: &mut PgConnection,
    space_ids: &[String],
) -> Result<HashMap<String, Vec<rakazo_contracts::spaces::BotSection>>, sqlx::Error> {
    let mut out: HashMap<String, Vec<rakazo_contracts::spaces::BotSection>> = HashMap::new();
    if space_ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        r#"SELECT "spaceId" AS space_id, id, name, position, "createdAt" AS created_at,
                  "updatedAt" AS updated_at
             FROM bot_sections WHERE "spaceId" = ANY($1)
            ORDER BY "spaceId" ASC, position ASC, "createdAt" ASC, id ASC"#,
    )
    .bind(space_ids)
    .fetch_all(&mut *conn)
    .await?;
    for row in &rows {
        let created: NaiveDateTime = row.try_get("created_at")?;
        let updated: NaiveDateTime = row.try_get("updated_at")?;
        out.entry(row.try_get::<String, _>("space_id")?)
            .or_default()
            .push(rakazo_contracts::spaces::BotSection {
                id: rakazo_contracts::ids::Id::new(row.try_get::<String, _>("id")?)
                    .unwrap_or_else(|_| rakazo_contracts::ids::Id::new("unknown").unwrap()),
                name: row.try_get("name")?,
                position: i64::from(row.try_get::<i32, _>("position")?),
                created_at: iso_of(naive_to_utc(created)),
                updated_at: iso_of(naive_to_utc(updated)),
            });
    }
    Ok(out)
}

/// Whether the person has chatted before (N8, TS
/// `hasChatHistory`): any bot, group or deletion row in
/// the actor's space or a space they created and are
/// still a member of. Ids only, never content.
pub async fn person_has_chats(
    conn: &mut PgConnection,
    user_id: &str,
    space_id: &str,
) -> Result<bool, sqlx::Error> {
    let found: bool = sqlx::query_scalar(
        r#"WITH owned AS (
             SELECT id FROM spaces WHERE "createdByUserId" = $1
               AND EXISTS (SELECT 1 FROM space_members sm
                            WHERE sm."spaceId" = spaces.id AND sm."userId" = $1)
             UNION SELECT $2
           )
           SELECT EXISTS (SELECT 1 FROM bots WHERE "spaceId" IN (SELECT id FROM owned))
               OR EXISTS (SELECT 1 FROM chat_groups WHERE "spaceId" IN (SELECT id FROM owned))
               OR EXISTS (SELECT 1 FROM bot_deletions WHERE "spaceId" IN (SELECT id FROM owned))"#,
    )
    .bind(user_id)
    .bind(space_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(found)
}

/// The channels of the listed spaces (N7, TS
/// `listForSpaces`): live bots with a thread, newest
/// first, each with its preview, the caller's unread
/// state and its automated senders (newest bot senders,
/// deduplicated by sender).
pub async fn channels(
    conn: &mut PgConnection,
    space_ids: &[String],
    user_id: &str,
) -> Result<Vec<rakazo_contracts::spaces::ExternalConversation>, sqlx::Error> {
    if space_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"SELECT e.id, e."spaceId", e."botId", e.provider, e."displayName",
                  e."participantNames", e."teamChatAmbientEnabled", e."teamChatRules",
                  e."automatedSenderPolicies", e."updatedAt",
                  t.id AS thread_id, tr.unread AS read_unread,
                  lm.id AS latest_id, lm.blocks AS latest_blocks
             FROM external_conversations e
             JOIN bots b ON b.id = e."botId" AND b."archivedAt" IS NULL
             JOIN threads t ON t."externalConversationId" = e.id
             LEFT JOIN thread_reads tr ON tr."threadId" = t.id
                                      AND tr."spaceId" = t."spaceId"
                                      AND tr."userId" = $2
             LEFT JOIN LATERAL (
               SELECT id, blocks FROM messages WHERE "threadId" = t.id
                ORDER BY seq DESC LIMIT 1
             ) lm ON TRUE
            WHERE e."spaceId" = ANY($1)
            ORDER BY e."updatedAt" DESC, e.id ASC"#,
    )
    .bind(space_ids)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let conversation_ids: Vec<String> = rows
        .iter()
        .map(|row| row.try_get::<String, _>("id").unwrap_or_default())
        .collect();
    let sender_rows = sqlx::query(
        r#"SELECT x.id AS conversation_id, em."senderId" AS sender_id,
                  em."senderName" AS sender_name
             FROM unnest($1::text[]) AS x(id)
             CROSS JOIN LATERAL (
               SELECT "senderId", "senderName", "createdAt" FROM external_messages
                WHERE "externalConversationId" = x.id AND "senderIsBot"
                ORDER BY "createdAt" DESC LIMIT 100
             ) em
            ORDER BY x.id ASC, em."createdAt" DESC"#,
    )
    .bind(&conversation_ids)
    .fetch_all(&mut *conn)
    .await?;
    // JS `new Map(...)`: position of a sender is its
    // newest message, its name the last write (oldest in
    // the window). Mirror that exactly.
    let mut senders_by_conversation: HashMap<String, Vec<rakazo_contracts::spaces::AutomatedSender>> =
        HashMap::new();
    for row in &sender_rows {
        let conversation_id: String = row.try_get("conversation_id")?;
        let sender_id: String = row.try_get("sender_id")?;
        let sender_name: String = row.try_get("sender_name")?;
        let list = senders_by_conversation.entry(conversation_id).or_default();
        match list.iter_mut().find(|sender| sender.id == sender_id) {
            Some(existing) => existing.name = sender_name,
            None => list.push(rakazo_contracts::spaces::AutomatedSender {
                id: sender_id,
                name: sender_name,
            }),
        }
    }

    let ring = crate::group_rows::send_keyring();
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: String = row.try_get("id")?;
        let space_id: String = row.try_get("spaceId")?;
        let thread_id: String = row.try_get("thread_id")?;
        let updated: NaiveDateTime = row.try_get("updatedAt")?;
        let preview = match row.try_get::<Option<serde_json::Value>, _>("latest_blocks")? {
            None => String::new(),
            Some(blocks) => {
                let location = rakazo_auth::content_crypto::ContentLocation {
                    table: "messages".to_owned(),
                    column: "blocks".to_owned(),
                    row_id: row.try_get("latest_id")?,
                    owner: thread_id.clone(),
                };
                match crate::content_read::open_json(
                    crate::content_read::ContentSource::Transaction(&mut *conn),
                    ring.as_deref(),
                    &space_id,
                    &location,
                    blocks,
                )
                .await
                {
                    Ok(opened) => {
                        let array = opened.as_array().cloned().unwrap_or_default();
                        crate::group_rows::preview_from_blocks(&array)
                    }
                    Err(_) => String::new(),
                }
            }
        };
        let policies: serde_json::Value = row.try_get("automatedSenderPolicies")?;
        let automated_sender_policies = match policies {
            serde_json::Value::Object(map) => map.into_iter().collect(),
            _ => Default::default(),
        };
        out.push(rakazo_contracts::spaces::ExternalConversation {
            id: rakazo_contracts::ids::Id::new(id.clone())
                .unwrap_or_else(|_| rakazo_contracts::ids::Id::new("unknown").unwrap()),
            space_id: id_of(&space_id),
            bot_id: id_of(&row.try_get::<String, _>("botId")?),
            provider: row.try_get("provider")?,
            display_name: row.try_get("displayName")?,
            participant_names: row.try_get("participantNames")?,
            team_chat_ambient_enabled: row.try_get("teamChatAmbientEnabled")?,
            team_chat_rules: row.try_get("teamChatRules")?,
            automated_sender_policies,
            automated_senders: senders_by_conversation.remove(&id).unwrap_or_default(),
            thread_id: id_of(&thread_id),
            preview,
            unread: row.try_get::<Option<bool>, _>("read_unread")?.unwrap_or(false),
            updated_at: iso_of(naive_to_utc(updated)),
        });
    }
    Ok(out)
}

fn id_of(value: &str) -> rakazo_contracts::ids::Id {
    rakazo_contracts::ids::Id::new(value.to_owned())
        .unwrap_or_else(|_| rakazo_contracts::ids::Id::new("unknown").unwrap())
}
