//! Inbound email saving (MSG-20): who a claimed address
//! reaches, candidate routines, thread resolution, the
//! inbox save with its files, and the unverified-owner
//! note. TS source: `apps/api/src/email/email-inbound.ts`
//! and `bot-mail-threading.ts`.

use std::sync::{Arc, Mutex, OnceLock};

use rakazo_auth::content_crypto::{ContentLocation, DataKey, seal_text, search_tokens};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::routines::{RoutineEventFilter, RoutineEventFilters};
use rakazo_core::inbound_email::{
    HEADER_MAX_CHARS, INBOX_DAILY_LIMIT, InboundEmail, LIST_STORED_MAX, ThreadMatchCandidate,
    extract_thread_tag, pick_best_matching_thread,
};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};

use crate::artifact_files::ArtifactFiles;
use crate::error::{DbError, Result};
use crate::inbound_mail_files::{AttachmentStoreError, StoredMailFile, store_mail_attachments};
use crate::inbound_routines::DeliverRoutine;

pub use crate::inbound_mail_files::StoredMailFile as MailFile;

/// The bot a claimed address reaches, with its space state
/// (TS the `claimed.bot` select).
#[derive(Clone, Debug)]
pub struct BotTarget {
    pub bot_id: String,
    pub space_id: String,
    pub user_id: String,
    pub conversation_mode: Option<String>,
    pub shared_thread_id: Option<String>,
    pub space_paused: bool,
}

impl BotTarget {
    /// A private-mode bot (TS `isPrivateBot`).
    pub fn is_private(&self) -> bool {
        self.conversation_mode.as_deref() == Some("private")
    }
}

/// The bot's owner as the receive flow reads it.
#[derive(Clone, Debug)]
pub struct OwnerInfo {
    pub email: String,
    pub verified: bool,
    pub deactivated: bool,
}

/// Finds the bot behind a claimed address name (TS
/// `botEmailAddress.findUnique` with its `bot` select).
/// Archived bots and bots without a shared chat read as
/// absent (the caller answers `no such bot`).
pub async fn load_bot_target(pool: &PgPool, name: &str) -> Result<Option<BotTarget>> {
    let row = sqlx::query(
        r#"SELECT b.id, b."spaceId", b."userId", b."conversationMode",
                  b."archivedAt", s."pausedAt"
           FROM bot_email_addresses a
           JOIN bots b ON b.id = a."botId"
           JOIN spaces s ON s.id = b."spaceId"
           WHERE a.name = $1"#,
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let archived: Option<chrono::NaiveDateTime> = row.try_get("archivedAt").unwrap_or_default();
    if archived.is_some() {
        return Ok(None);
    }
    let bot_id: String = row.try_get("id").unwrap_or_default();
    let shared_thread_id: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "botId" = $1 ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
    )
    .bind(&bot_id)
    .fetch_optional(pool)
    .await?;
    if shared_thread_id.is_none() {
        return Ok(None);
    }
    Ok(Some(BotTarget {
        bot_id,
        space_id: row.try_get("spaceId").unwrap_or_default(),
        user_id: row.try_get("userId").unwrap_or_default(),
        conversation_mode: row.try_get("conversationMode").unwrap_or_default(),
        shared_thread_id,
        space_paused: row
            .try_get::<Option<chrono::NaiveDateTime>, _>("pausedAt")
            .unwrap_or_default()
            .is_some(),
    }))
}

/// The chat this bot's owner mail reaches (TS
/// `ownerChatThreadId`): the shared chat, or the owner's
/// member thread on a private bot (created when missing).
pub async fn owner_chat_thread(conn: &mut PgConnection, target: &BotTarget) -> Result<String> {
    if !target.is_private() {
        return Ok(target
            .shared_thread_id
            .clone()
            .expect("shared thread checked at load"));
    }
    let thread_id = crate::bot_messages::ensure_member_thread(
        conn,
        &target.space_id,
        &target.user_id,
        &target.bot_id,
    )
    .await
    .map_err(|error| match error {
        crate::bot_messages::BotMessagesError::Storage(inner) => DbError::Sqlx(inner),
        crate::bot_messages::BotMessagesError::HistoryWrite => {
            DbError::Message("run history write failed".to_owned())
        }
    })?;
    Ok(thread_id)
}

/// The bot owner's account facts (TS the `user.findUnique`
/// select).
pub async fn load_owner(pool: &PgPool, user_id: &str) -> Result<Option<OwnerInfo>> {
    let row =
        sqlx::query(r#"SELECT email, "emailVerified", "deactivatedAt" FROM "user" WHERE id = $1"#)
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|row| OwnerInfo {
        email: row.try_get("email").unwrap_or_default(),
        verified: row.try_get("emailVerified").unwrap_or(false),
        deactivated: row
            .try_get::<Option<chrono::NaiveDateTime>, _>("deactivatedAt")
            .unwrap_or_default()
            .is_some(),
    }))
}

/// Whether the space is paused right now (TS
/// `spacePaused`).
pub async fn space_is_paused(pool: &PgPool, space_id: &str) -> Result<bool> {
    let paused: Option<chrono::NaiveDateTime> =
        sqlx::query_scalar(r#"SELECT "pausedAt" FROM spaces WHERE id = $1"#)
            .bind(space_id)
            .fetch_optional(pool)
            .await?
            .flatten();
    Ok(paused.is_some())
}

fn log_unreadable_routine_once(id: &str) {
    static LOGGED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let logged = LOGGED.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    if let Ok(mut set) = logged.lock()
        && set.insert(id.to_owned())
    {
        tracing::warn!(routine_id = %id, "email routine conditions cannot be read; it starts on none");
    }
}

/// The bot's active email routines this sender may start
/// (TS the `candidates` query): newest first, filtered by
/// `emailSenders` in the query and by the owner rule
/// (their own routines; a member routine only in that
/// member's private chat thread). Unreadable rows are
/// dropped with one log line, as TS skips them.
pub async fn load_candidates(
    pool: &PgPool,
    target: &BotTarget,
    thread_id: &str,
    allowed: &[&str],
) -> Result<Vec<(DeliverRoutine, Option<RoutineEventFilter>)>> {
    if allowed.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"SELECT r.id, r.name, r.prompt, r."modelProvider", r."modelId",
                  r."thinkingLevel", r."eventFilters", r."memberUserId"
           FROM routines r
           WHERE r."botId" = $1 AND r."spaceId" = $2 AND r.active
             AND r."userId" = $3
             AND (r."memberUserId" IS NULL OR (
                   r."memberUserId" = $3
                   AND EXISTS (SELECT 1 FROM bots b
                               WHERE b.id = $1 AND b."conversationMode" = 'private')
                   AND EXISTS (SELECT 1 FROM threads t
                               WHERE t.id = $4 AND t."memberUserId" = $3)
                 ))
             AND r."emailSenders" = ANY($5)
           ORDER BY r."updatedAt" DESC"#,
    )
    .bind(&target.bot_id)
    .bind(&target.space_id)
    .bind(&target.user_id)
    .bind(thread_id)
    .bind(allowed)
    .fetch_all(pool)
    .await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: String = match row.try_get("id") {
            Ok(id) => id,
            Err(_) => continue,
        };
        let parsed: Result<DeliverRoutine> = (|| {
            Ok(DeliverRoutine {
                member_user_id: row.try_get("memberUserId")?,
                name: row.try_get("name")?,
                prompt: row.try_get("prompt")?,
                model_provider: row.try_get("modelProvider")?,
                model_id: row.try_get("modelId")?,
                thinking_level: row.try_get("thinkingLevel")?,
            })
        })();
        let Ok(routine) = parsed else {
            log_unreadable_routine_once(&id);
            continue;
        };
        let filters_value: Value = row.try_get("eventFilters").unwrap_or(Value::Null);
        match serde_json::from_value::<RoutineEventFilters>(filters_value) {
            Ok(mut all) => items.push((routine, all.remove("email"))),
            Err(_) => log_unreadable_routine_once(&id),
        }
    }
    Ok(items)
}

/// How many non-sent messages this bot received in the
/// last 24 hours (TS the inbox cap count).
pub async fn recent_received_count(pool: &PgPool, bot_id: &str) -> Result<i64> {
    let count: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM bot_email_messages
           WHERE "botId" = $1 AND NOT sent AND "receivedAt" >= now() - interval '24 hours'"#,
    )
    .bind(bot_id)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// Resolves the inbound thread (TS `resolveInboundThread`):
/// a `+t.` tag in recipient/To/Cc this bot has, else the
/// newest matching reference, else a row referring to this
/// message; `None` starts a new thread.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_inbound_thread(
    conn: &mut PgConnection,
    bot_id: &str,
    message_id: Option<&str>,
    references: &[String],
    recipient: &str,
    to: &[String],
    cc: &[String],
    domain: &str,
) -> Result<Option<String>> {
    let mut tagged_ids: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for address in std::iter::once(recipient)
        .chain(to.iter().map(String::as_str))
        .chain(cc.iter().map(String::as_str))
    {
        let Some(tagged) = extract_thread_tag(address, domain) else {
            continue;
        };
        if seen.contains(&tagged) {
            continue;
        }
        seen.push(tagged.clone());
        tagged_ids.push(tagged);
        if tagged_ids.len() >= 16 {
            break;
        }
    }
    if !tagged_ids.is_empty() {
        let rows = sqlx::query(
            r#"SELECT id, "threadId" FROM bot_email_messages
               WHERE "botId" = $1 AND ("threadId" = ANY($2) OR id = ANY($2))"#,
        )
        .bind(bot_id)
        .bind(&tagged_ids)
        .fetch_all(&mut *conn)
        .await?;
        if !rows.is_empty() {
            let mut by_tag: std::collections::HashMap<String, (String, Option<String>)> =
                std::collections::HashMap::new();
            for row in &rows {
                let id: String = row.try_get("id").unwrap_or_default();
                let thread_id: Option<String> = row.try_get("threadId").unwrap_or_default();
                if let Some(thread) = &thread_id {
                    by_tag
                        .entry(thread.clone())
                        .or_insert_with(|| (id.clone(), thread_id.clone()));
                }
                by_tag.entry(id.clone()).or_insert((id, thread_id));
            }
            for tag in &tagged_ids {
                if let Some((id, thread_id)) = by_tag.get(tag) {
                    return Ok(Some(thread_id.clone().unwrap_or_else(|| id.clone())));
                }
            }
        }
    }
    let mut ref_ids: Vec<String> = Vec::new();
    for reference in references.iter().filter(|r| !r.is_empty()) {
        if !ref_ids.contains(reference) {
            ref_ids.push(reference.clone());
        }
    }
    let ref_ids: Vec<String> = ref_ids.iter().rev().take(32).rev().cloned().collect();
    if ref_ids.is_empty() && message_id.is_none() {
        return Ok(None);
    }
    let rows = sqlx::query(
        r#"SELECT id, "threadId", "messageId",
                  to_char("receivedAt", 'YYYY-MM-DD HH24:MI:SS.US') AS received_at
           FROM bot_email_messages
           WHERE "botId" = $1 AND ("messageId" = ANY($2) OR $3::text = ANY("references"))
           ORDER BY "receivedAt" DESC
           LIMIT 64"#,
    )
    .bind(bot_id)
    .bind(&ref_ids)
    .bind(message_id)
    .fetch_all(&mut *conn)
    .await?;
    let matches: Vec<ThreadMatchCandidate> = rows
        .iter()
        .map(|row| ThreadMatchCandidate {
            id: row.try_get("id").unwrap_or_default(),
            thread_id: row.try_get("threadId").unwrap_or_default(),
            message_id: row.try_get("messageId").unwrap_or_default(),
            received_at: row.try_get("received_at").unwrap_or_default(),
        })
        .collect();
    Ok(pick_best_matching_thread(&matches, &ref_ids))
}

fn seal_with(key: &DataKey, row_id: &str, bot_id: &str, column: &str, value: &str) -> String {
    seal_text(
        key,
        &ContentLocation {
            table: "bot_email_messages".to_owned(),
            column: column.to_owned(),
            row_id: row_id.to_owned(),
            owner: bot_id.to_owned(),
        },
        value,
    )
}

fn mail_tokens(key: &DataKey, fields: [&str; 4]) -> Vec<i32> {
    let owned: Vec<String> = fields.iter().map(|f| (*f).to_owned()).collect();
    search_tokens(key, &fields.join("\n"), &owned, false)
}

fn files_of(value: &Value) -> Vec<StoredMailFile> {
    crate::bot_mail_rows::stored_email_attachments(value)
        .into_iter()
        .map(|file| StoredMailFile {
            artifact_id: file.artifact_id.map(|id| id.as_str().to_owned()),
            name: file.name,
            mime_type: file.mime_type,
            size: file.size.unwrap_or(0),
        })
        .collect()
}

/// Save options (TS `saveToInbox` options).
pub struct SaveOptions {
    pub domain: String,
    pub recipient: String,
    pub capped: bool,
    pub verified: bool,
    pub keep_files: bool,
    pub standalone: bool,
}

/// What saving a mail produced (TS `saveToInbox` result).
#[derive(Clone, Debug)]
pub struct SavedMail {
    pub id: String,
    pub files: Vec<StoredMailFile>,
    pub created: bool,
}

/// Saves the message to the bot's inbox once, or finds
/// it saved; `None` when the inbox is full (TS
/// `saveToInbox`; N13, N15). A copy that earned files
/// and the whole text adds what an earlier copy saved
/// without them.
#[allow(clippy::too_many_arguments)]
pub async fn save_to_inbox(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    files: &ArtifactFiles,
    target: &BotTarget,
    email: &InboundEmail,
    options: &SaveOptions,
    max_bytes: usize,
) -> Result<Option<SavedMail>> {
    let member_user_id: Option<String> = target.is_private().then(|| target.user_id.clone());
    let repo = crate::bot_mail::BotMailRepository::with_keyring(pool.clone(), ring.cloned());
    let found: Option<(String, Value)> = sqlx::query_as(
        r#"SELECT id, attachments FROM bot_email_messages
           WHERE "botId" = $1 AND key = $2"#,
    )
    .bind(&target.bot_id)
    .bind(&email.key)
    .fetch_optional(pool)
    .await?;
    if let Some((found_id, raw_attachments)) = found {
        return saved_existing(
            pool,
            ring,
            files,
            &repo,
            target,
            email,
            options,
            member_user_id.as_deref(),
            &found_id,
            &raw_attachments,
            None,
            max_bytes,
        )
        .await
        .map(Some);
    }
    if options.capped && recent_received_count(pool, &target.bot_id).await? >= INBOX_DAILY_LIMIT {
        return Ok(None);
    }
    let stored_files = if options.keep_files {
        store_mail_attachments(
            pool,
            ring.map(Arc::as_ref),
            files,
            &target.space_id,
            &target.user_id,
            &target.bot_id,
            member_user_id.as_deref(),
            email,
            options.standalone,
            max_bytes,
        )
        .await
        .map_err(|error| match error {
            AttachmentStoreError::Storage(inner) => inner,
            AttachmentStoreError::Refused => {
                DbError::Message("attachment refused outside store_mail_attachments".to_owned())
            }
        })?
    } else {
        email
            .attachments
            .iter()
            .filter(|file| !file.inline)
            .map(|file| StoredMailFile {
                artifact_id: None,
                name: file.name.chars().take(HEADER_MAX_CHARS).collect(),
                mime_type: None,
                size: 0,
            })
            .collect()
    };
    let attachments_json: Vec<Value> = stored_files.iter().map(StoredMailFile::to_json).collect();
    let row_id = crate::bot_mail::new_row_id();
    let text: &str = if options.keep_files {
        &email.whole_text
    } else {
        &email.text
    };
    let data_key = match ring {
        Some(ring) => crate::space_keys::ensure_current_key(pool, ring, &target.space_id).await?,
        None => None,
    };
    let seal = |column: &str, value: &str| -> String {
        match &data_key {
            Some(key) => seal_with(key, &row_id, &target.bot_id, column, value),
            None => value.to_owned(),
        }
    };
    let shortened = |s: &str| -> String { s.chars().take(HEADER_MAX_CHARS).collect() };
    let from = email.from.as_ref().expect("sender checked by caller");
    let stored_fields = [
        from.address.clone(),
        shortened(&from.name),
        shortened(&email.subject),
        text.to_owned(),
    ];
    let tokens: Option<Vec<i32>> = data_key.as_ref().map(|key| {
        mail_tokens(
            key,
            [
                &stored_fields[0],
                &stored_fields[1],
                &stored_fields[2],
                &stored_fields[3],
            ],
        )
    });
    let mut tx = pool.begin().await?;
    let resolved = resolve_inbound_thread(
        &mut tx,
        &target.bot_id,
        email.message_id.as_deref(),
        &email.references,
        &options.recipient,
        &email.to,
        &email.cc,
        &options.domain,
    )
    .await?;
    let thread_id = resolved.unwrap_or_else(|| row_id.clone());
    let inserted = sqlx::query(
        r#"INSERT INTO bot_email_messages
             (id, "spaceId", "botId", key, "messageId", "threadId", "references",
              "fromAddress", "fromName", verified, sent, "to", cc, subject, text,
              "searchTokens", attachments, "receivedAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,FALSE,$11,$12,$13,$14,$15,$16,now())
           ON CONFLICT ("botId", key) DO NOTHING
           RETURNING id"#,
    )
    .bind(&row_id)
    .bind(&target.space_id)
    .bind(&target.bot_id)
    .bind(&email.key)
    .bind(&email.message_id)
    .bind(&thread_id)
    .bind(&email.references)
    .bind(seal("fromAddress", &stored_fields[0]))
    .bind(seal("fromName", &stored_fields[1]))
    .bind(options.verified)
    .bind(&email.to[..email.to.len().min(LIST_STORED_MAX)])
    .bind(&email.cc[..email.cc.len().min(LIST_STORED_MAX)])
    .bind(seal("subject", &stored_fields[2]))
    .bind(seal("text", &stored_fields[3]))
    .bind(&tokens)
    .bind(json!(attachments_json))
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    match inserted {
        Some(_) => Ok(Some(SavedMail {
            id: row_id,
            files: stored_files,
            created: true,
        })),
        None => {
            let found: Option<(String, Value)> = sqlx::query_as(
                r#"SELECT id, attachments FROM bot_email_messages
                   WHERE "botId" = $1 AND key = $2"#,
            )
            .bind(&target.bot_id)
            .bind(&email.key)
            .fetch_optional(pool)
            .await?;
            let (found_id, raw) = found.expect("race winner row exists");
            saved_existing(
                pool,
                ring,
                files,
                &repo,
                target,
                email,
                options,
                member_user_id.as_deref(),
                &found_id,
                &raw,
                Some(stored_files),
                max_bytes,
            )
            .await
            .map(Some)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn saved_existing(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    files: &ArtifactFiles,
    repo: &crate::bot_mail::BotMailRepository,
    target: &BotTarget,
    email: &InboundEmail,
    options: &SaveOptions,
    member_user_id: Option<&str>,
    found_id: &str,
    raw_attachments: &Value,
    already_stored: Option<Vec<StoredMailFile>>,
    max_bytes: usize,
) -> Result<SavedMail> {
    let existing = repo
        .message_by_id(&target.space_id, &target.bot_id, found_id)
        .await?
        .expect("found row opens");
    // A copy that earned the whole body replaces the cut one.
    if options.keep_files
        && email.whole_text != existing.text
        && (existing.text == email.text
            || email
                .previous_text
                .as_deref()
                .is_some_and(|prev| prev == existing.text))
    {
        let data_key = match ring {
            Some(ring) => {
                crate::space_keys::ensure_current_key(pool, ring, &target.space_id).await?
            }
            None => None,
        };
        if let Some(key) = &data_key {
            let fields = [
                existing.from_address.clone(),
                existing.from_name.clone(),
                existing.subject.clone(),
            ];
            let tokens = mail_tokens(key, [&fields[0], &fields[1], &fields[2], &email.whole_text]);
            sqlx::query(
                r#"UPDATE bot_email_messages
                   SET "fromAddress" = $2, "fromName" = $3, subject = $4, text = $5,
                       "searchTokens" = $6
                   WHERE id = $1"#,
            )
            .bind(found_id)
            .bind(seal_with(
                key,
                found_id,
                &target.bot_id,
                "fromAddress",
                &fields[0],
            ))
            .bind(seal_with(
                key,
                found_id,
                &target.bot_id,
                "fromName",
                &fields[1],
            ))
            .bind(seal_with(
                key,
                found_id,
                &target.bot_id,
                "subject",
                &fields[2],
            ))
            .bind(seal_with(
                key,
                found_id,
                &target.bot_id,
                "text",
                &email.whole_text,
            ))
            .bind(&tokens)
            .execute(pool)
            .await?;
        } else {
            sqlx::query(r#"UPDATE bot_email_messages SET text = $2 WHERE id = $1"#)
                .bind(found_id)
                .bind(&email.whole_text)
                .execute(pool)
                .await?;
        }
    }
    let existing_files = files_of(raw_attachments);
    let empty_list = raw_attachments
        .as_array()
        .is_some_and(|items| items.is_empty());
    if !options.keep_files
        || email.attachments.is_empty()
        || (existing_files.is_empty() && !empty_list)
        || existing_files.iter().any(|f| f.artifact_id.is_some())
    {
        return Ok(SavedMail {
            id: found_id.to_owned(),
            files: existing_files,
            created: false,
        });
    }
    let kept = match already_stored {
        Some(files) => files,
        None => store_mail_attachments(
            pool,
            ring.map(Arc::as_ref),
            files,
            &target.space_id,
            &target.user_id,
            &target.bot_id,
            member_user_id,
            email,
            options.standalone,
            max_bytes,
        )
        .await
        .map_err(|error| match error {
            AttachmentStoreError::Storage(inner) => inner,
            AttachmentStoreError::Refused => {
                DbError::Message("attachment refused outside store_mail_attachments".to_owned())
            }
        })?,
    };
    if kept.iter().any(|f| f.artifact_id.is_some()) {
        let attachments_json: Vec<Value> = kept.iter().map(StoredMailFile::to_json).collect();
        sqlx::query(r#"UPDATE bot_email_messages SET attachments = $2 WHERE id = $1"#)
            .bind(found_id)
            .bind(json!(attachments_json))
            .execute(pool)
            .await?;
    }
    Ok(SavedMail {
        id: found_id.to_owned(),
        files: kept,
        created: false,
    })
}

/// The unverified-owner note text (TS
/// `UNVERIFIED_OWNER_MAIL_NOTE`).
pub const UNVERIFIED_OWNER_MAIL_NOTE: &str =
    "An email from your address couldn't be verified, so it wasn't acted on.";

/// Posts the once-a-day unverified-owner note (TS
/// `noteUnverifiedOwnerMail`; N20): claim the address
/// row, write the system message and its event in one
/// transaction, assert the chat is still open (a moved
/// chat rolls the claim back too), then notify. Returns
/// whether a note landed.
pub async fn note_unverified_owner_mail(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    target: &BotTarget,
    thread_id: &str,
    address_name: &str,
) -> Result<bool> {
    let due = chrono::Utc::now().naive_utc() - chrono::Duration::days(1);
    let mut tx = pool.begin().await?;
    let claimed = sqlx::query(
        r#"UPDATE bot_email_addresses SET "unverifiedNoticeAt" = now()
           WHERE name = $1 AND "botId" = $2
             AND ("unverifiedNoticeAt" IS NULL OR "unverifiedNoticeAt" < $3)"#,
    )
    .bind(address_name)
    .bind(&target.bot_id)
    .bind(due)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() != 1 {
        tx.rollback().await?;
        return Ok(false);
    }
    let blocks = json!([{ "kind": "meta", "text": UNVERIFIED_OWNER_MAIL_NOTE }]);
    let key = crate::reactions::space_key(ring, &target.space_id);
    let message_id = crate::chat_blocks::new_id("msg");
    let blocks_text_value: Value = match &key {
        Some(key) => Value::String(seal_text(
            key,
            &ContentLocation {
                table: "messages".to_owned(),
                column: "blocks".to_owned(),
                row_id: message_id.clone(),
                owner: thread_id.to_owned(),
            },
            &serde_json::to_string(&blocks).unwrap_or_default(),
        )),
        None => blocks.clone(),
    };
    let seq: i32 = sqlx::query_scalar(
        r#"UPDATE threads SET "nextMessageSeq" = "nextMessageSeq" + 1
           WHERE id = $1 RETURNING "nextMessageSeq" - 1"#,
    )
    .bind(thread_id)
    .fetch_one(&mut *tx)
    .await?;
    crate::chat_blocks::mark_unread_for_members(&mut tx, thread_id, &target.space_id, seq, None)
        .await?;
    let search_tokens: Vec<i32> = match &key {
        Some(key) => rakazo_auth::content_rows::message_search_tokens(key, &blocks, None),
        None => Vec::new(),
    };
    let blocks_text = serde_json::to_string(&blocks_text_value)
        .map_err(|error| DbError::Message(format!("note blocks: {error}")))?;
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId",
                                 "replyToMessageId", "replyQuote", "replyQuotes", "runId",
                                 "clientNonce", "searchTokens", "createdAt")
           VALUES ($1, $2, $3, 'system', $4::jsonb, $5, NULL, NULL, NULL, NULL, NULL, NULL, $6, now())"#,
    )
    .bind(&message_id)
    .bind(thread_id)
    .bind(seq)
    .bind(&blocks_text)
    .bind(&target.bot_id)
    .bind(&search_tokens)
    .execute(&mut *tx)
    .await?;
    let event_seq = crate::chat_blocks::append_event_in(
        &mut tx,
        key.as_ref(),
        &target.space_id,
        thread_id,
        &target.bot_id,
        "thread.message.created",
        json!({ "messageId": message_id, "role": "system", "blocks": blocks }),
    )
    .await?;
    let posted = crate::chat_blocks::Posted {
        message_id,
        seq,
        event_seq,
    };
    if !chat_is_open(&mut tx, target, thread_id).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.commit().await?;
    crate::chat_blocks::notify_thread(pool, thread_id, posted.event_seq).await;
    Ok(true)
}

/// Whether `thread_id` is still the owner's chat for
/// this bot (TS `assertBotChatOpen` inside the note's
/// transaction): the shared chat of a shared bot, or the
/// owner's member thread of a private bot whose owner is
/// still a space member.
async fn chat_is_open(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    target: &BotTarget,
    thread_id: &str,
) -> Result<bool> {
    let bot = sqlx::query(
        r#"SELECT "conversationMode", "userId" FROM bots
           WHERE id = $1 AND "spaceId" = $2 FOR SHARE"#,
    )
    .bind(&target.bot_id)
    .bind(&target.space_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(bot) = bot else {
        return Ok(false);
    };
    let bot_private = bot
        .try_get::<Option<String>, _>("conversationMode")
        .unwrap_or_default()
        .as_deref()
        == Some("private");
    let bot_user: String = bot.try_get("userId").unwrap_or_default();
    if bot_user != target.user_id {
        return Ok(false);
    }
    let thread =
        sqlx::query(r#"SELECT "botId", "memberBotId", "memberUserId" FROM threads WHERE id = $1"#)
            .bind(thread_id)
            .fetch_optional(&mut **tx)
            .await?;
    let Some(thread) = thread else {
        return Ok(false);
    };
    let shared_bot: Option<String> = thread.try_get("botId").unwrap_or_default();
    if shared_bot.as_deref() == Some(target.bot_id.as_str()) {
        return Ok(!bot_private);
    }
    let member_bot: Option<String> = thread.try_get("memberBotId").unwrap_or_default();
    let member_user: Option<String> = thread.try_get("memberUserId").unwrap_or_default();
    if member_bot.as_deref() != Some(target.bot_id.as_str())
        || member_user.as_deref() != Some(target.user_id.as_str())
        || !bot_private
    {
        return Ok(false);
    }
    let member: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(&target.space_id)
    .bind(&target.user_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(member.is_some())
}
