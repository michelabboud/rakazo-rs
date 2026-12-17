//! First-chat transactions (ACC-8): the bot thread a person chats
//! with, the first-bot lookups, the greeting run, the focus card,
//! answering it, and flipping app cards to connected with their
//! follow-up runs. Notify and wake happen only after commit.
//! TS sources: apps/api/src/account/onboarding.ts, first-bot.ts,
//! bots/bot-intro.ts, bots/bot-thread.ts, integrations/
//! connection-follow-up.ts; packages/db/src/bots/member-threads.ts,
//! spaces/groups.ts, threads/thread-reads.ts.

use std::collections::HashSet;

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use rakazo_auth::content_crypto::{ContentLocation, DataKey, seal_text};
use rakazo_auth::content_rows::{ContentKeyRing, seal_mirror_prompt};
use rakazo_core::app_connect::PresetDef;

use crate::chat_blocks::{
    ChangedBlocks, change_blocks, lock_thread, new_id, notify_thread, post_in, stored_blocks,
    thread_messages_all, wake_run, write_changed_in,
};
use crate::error::DbError;
use crate::space_policy;
use crate::system_tx::{Isolation, is_conflict};
use crate::tenant::{Tenant, TenantError};

pub use crate::onboarding_connected::{MarkConnected, mark_app_connected};

/// Isolation failures get the TS retry treatment (THREAD_LOCK options):
/// the whole transaction may run again.
pub(crate) const MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, thiserror::Error)]
pub enum OnboardingError {
    /// TS `IsolationError`: not found is not found.
    #[error("resource not found")]
    NotFound,
    #[error("tenant database operation failed")]
    Tenant(#[from] TenantError),
    #[error("onboarding storage failed: {0}")]
    Storage(#[from] DbError),
}

impl From<sqlx::Error> for OnboardingError {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(error.into())
    }
}

impl From<space_policy::SpacePolicyError> for OnboardingError {
    fn from(error: space_policy::SpacePolicyError) -> Self {
        match error {
            space_policy::SpacePolicyError::Storage(inner) => Self::Storage(inner),
            other => Self::Storage(DbError::Message(other.to_string())),
        }
    }
}

pub type Result<T> = std::result::Result<T, OnboardingError>;

pub(crate) fn conflicted(error: &OnboardingError) -> bool {
    match error {
        OnboardingError::Tenant(TenantError::Database(sqlx_error)) => is_conflict(sqlx_error),
        OnboardingError::Storage(DbError::Sqlx(sqlx_error)) => is_conflict(sqlx_error),
        _ => false,
    }
}

/// The space's current sealing key, minted before the caller's
/// transaction begins (key minting commits on its own pool path).
pub(crate) async fn sealing_key(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    space_id: &str,
) -> Result<Option<DataKey>> {
    match ring {
        Some(ring) => Ok(crate::space_keys::ensure_current_key(pool, ring, space_id).await?),
        None => Ok(None),
    }
}

pub(crate) fn tenant<'a>(space_id: &'a str, user_id: &'a str) -> Tenant<'a> {
    Tenant { space_id, user_id }
}

/// The caller's chat with a bot (TS `requireBotThread`): the bot's
/// shared chat for a shared bot; the caller's own member chat for a
/// private bot, created on first use. Unknown bot, bot of another
/// space, or a shared bot with no chat: `NotFound`.
pub async fn require_bot_thread(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
) -> Result<String> {
    let (mut tx, _membership) = tenant(space_id, user_id)
        .begin_write(pool, Isolation::ReadCommitted)
        .await?;
    let bot: Option<(String, String)> = sqlx::query_as(
        r#"SELECT id, "conversationMode" FROM bots WHERE id = $1 AND "spaceId" = $2"#,
    )
    .bind(bot_id)
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((_, conversation_mode)) = bot else {
        return Err(OnboardingError::NotFound);
    };
    // conversationModeOf: exactly "private" is private; anything else shared.
    let thread_id = if conversation_mode != "private" {
        let own: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM threads WHERE "botId" = $1 ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
        )
        .bind(bot_id)
        .fetch_optional(&mut *tx)
        .await?;
        own.ok_or(OnboardingError::NotFound)?
    } else {
        ensure_member_thread_on(&mut tx, space_id, user_id, bot_id).await?
    };
    tx.commit().await?;
    Ok(thread_id)
}

/// TS `ensureMemberThread`: the member's private chat with the bot,
/// created when missing (a concurrent create settles on one row).
async fn ensure_member_thread_on(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
) -> Result<String> {
    let existing: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "memberBotId" = $1 AND "memberUserId" = $2
           ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
    )
    .bind(bot_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(id) = existing {
        return Ok(id);
    }
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "memberBotId", "memberUserId", "userId", "createdAt")
           VALUES ($1, $2, $3, $4, $4, now())
           ON CONFLICT DO NOTHING"#,
    )
    .bind(new_id("thread"))
    .bind(space_id)
    .bind(bot_id)
    .bind(user_id)
    .execute(&mut *conn)
    .await?;
    let created: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "memberBotId" = $1 AND "memberUserId" = $2
           ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
    )
    .bind(bot_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    created.ok_or_else(|| {
        OnboardingError::Storage(DbError::Message("Member chat was not created".to_owned()))
    })
}

/// F1 (TS `existingFirstBot`): the not-archived bot of this space with
/// the first-bot spawn key, else the oldest named exactly `Chief`.
pub async fn existing_first_bot(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
) -> Result<Option<String>> {
    let (mut tx, _membership) = tenant(space_id, user_id).read(pool).await?;
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        r#"SELECT id, "spawnKey" FROM bots
           WHERE "spaceId" = $1 AND "archivedAt" IS NULL
             AND ("spawnKey" = $2 OR name = 'Chief')
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(space_id)
    .bind(rakazo_contracts::bots::FIRST_BOT_SPAWN_KEY)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows
        .iter()
        .find(|(_, spawn_key)| {
            spawn_key.as_deref() == Some(rakazo_contracts::bots::FIRST_BOT_SPAWN_KEY)
        })
        .or_else(|| rows.first())
        .map(|(id, _)| id.clone()))
}

/// F2 (TS `hasChatHistory`, run in the system context): whether any
/// bot, chat group or bot deletion exists in this space or in any
/// space the person created and is still a member of. Ids only.
pub async fn has_chat_history(pool: &PgPool, space_id: &str, user_id: &str) -> Result<bool> {
    let mut tx = crate::system_tx::begin(
        pool,
        "first bot checks the person's own Spaces for chats",
        Isolation::ReadCommitted,
    )
    .await?;
    let created: Vec<String> = sqlx::query_scalar(
        r#"SELECT id FROM spaces s
           WHERE s."createdByUserId" = $1
             AND EXISTS (SELECT 1 FROM space_members m
                         WHERE m."spaceId" = s.id AND m."userId" = $1)"#,
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut space_ids = vec![space_id.to_owned()];
    space_ids.extend(created);
    let found: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM bots WHERE "spaceId" = ANY($1))
                OR EXISTS (SELECT 1 FROM chat_groups WHERE "spaceId" = ANY($1))
                OR EXISTS (SELECT 1 FROM bot_deletions WHERE "spaceId" = ANY($1))"#,
    )
    .bind(&space_ids)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(found)
}

/// S1 (TS `startOnboarding`): whether this bot is the oldest
/// not-archived bot of the space (creation time, then id).
pub async fn start_first_bot(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
) -> Result<bool> {
    let _thread_id = require_bot_thread(pool, space_id, user_id, bot_id).await?;
    let (mut tx, _membership) = tenant(space_id, user_id).read(pool).await?;
    let oldest: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM bots WHERE "spaceId" = $1 AND "archivedAt" IS NULL
           ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
    )
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(oldest.as_deref() == Some(bot_id))
}

/// Seal one task prompt (TS `Task.prompt` spec location).
fn sealed_task_prompt(
    key: Option<&DataKey>,
    task_id: &str,
    thread_id: &str,
    prompt: &str,
) -> String {
    match key {
        Some(key) => seal_text(
            key,
            &ContentLocation {
                table: "tasks".to_owned(),
                column: "prompt".to_owned(),
                row_id: task_id.to_owned(),
                owner: thread_id.to_owned(),
            },
            prompt,
        ),
        None => prompt.to_owned(),
    }
}

/// Mirror one canonical run into `rakazo_runs` (the routines writer's
/// pattern, so the worker executor sees the run too).
#[allow(clippy::too_many_arguments)]
async fn insert_run_mirror(
    conn: &mut PgConnection,
    key: Option<&DataKey>,
    run_id: &str,
    thread_id: &str,
    prompt: &str,
) -> Result<()> {
    let sealed = match key {
        Some(key) => seal_mirror_prompt(
            key,
            &ContentLocation {
                table: "rakazo_runs".to_owned(),
                column: "prompt".to_owned(),
                row_id: run_id.to_owned(),
                owner: thread_id.to_owned(),
            },
            prompt,
        ),
        None => prompt.to_owned(),
    };
    sqlx::query(
        r#"INSERT INTO public.rakazo_runs
           (run_id, bot_id, thread_id, prompt, model_provider, model_id, status, status_history,
            task_id, space_id, user_id, created_at, updated_at, trigger)
           SELECT id, "botId", "threadId", $2, "modelProvider", "modelId", status,
                  jsonb_build_array(status), "taskId", "spaceId", "userId", "createdAt", "updatedAt", trigger
           FROM runs WHERE id = $1
           ON CONFLICT (run_id) DO NOTHING"#,
    )
    .bind(run_id)
    .bind(sealed)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Insert the canonical task + run pair and its mirror, inside the
/// caller's transaction (TS `queueConnectionFollowUp` and the intro's
/// task/run create). Returns the run id.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn insert_task_run(
    conn: &mut PgConnection,
    key: Option<&DataKey>,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    thread_id: &str,
    prompt: &str,
    trigger: &str,
    client_nonce: Option<&str>,
    source_message_id: Option<&str>,
) -> Result<String> {
    let task_id = new_id("task");
    let sealed_prompt = sealed_task_prompt(key, &task_id, thread_id, prompt);
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', now(), now())"#,
    )
    .bind(&task_id)
    .bind(space_id)
    .bind(bot_id)
    .bind(thread_id)
    .bind(user_id)
    .bind(&sealed_prompt)
    .execute(&mut *conn)
    .await?;
    let run_id = new_id("run");
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
                             "clientNonce", "sourceMessageId", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', $7, $8, $9, now(), now())"#,
    )
    .bind(&run_id)
    .bind(space_id)
    .bind(bot_id)
    .bind(thread_id)
    .bind(&task_id)
    .bind(user_id)
    .bind(trigger)
    .bind(client_nonce)
    .bind(source_message_id)
    .execute(&mut *conn)
    .await?;
    insert_run_mirror(conn, key, &run_id, thread_id, prompt).await?;
    Ok(run_id)
}

/// G4/G5 (TS `enqueueBotIntroRun` transaction): thread `FOR UPDATE`;
/// nothing when the bot has any run; else the queued `created` run.
/// The run is woken after the commit. `None` means nothing started.
pub async fn introduce_bot(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    thread_id: &str,
    prompt: &str,
) -> Result<Option<String>> {
    let key = sealing_key(pool, ring, space_id).await?;
    crate::public_tasks::ensure_run_schema(pool).await?;
    let mut attempt = 0;
    loop {
        attempt += 1;
        match introduce_once(pool, &key, space_id, user_id, bot_id, thread_id, prompt).await {
            Ok(run_id) => {
                if let Some(run_id) = &run_id {
                    wake_run(pool, run_id).await;
                }
                return Ok(run_id);
            }
            Err(error) if attempt < MAX_ATTEMPTS && conflicted(&error) => continue,
            Err(error) => return Err(error),
        }
    }
}

async fn introduce_once(
    pool: &PgPool,
    key: &Option<DataKey>,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    thread_id: &str,
    prompt: &str,
) -> Result<Option<String>> {
    let (mut tx, _membership) = tenant(space_id, user_id)
        .begin_write(pool, Isolation::Serializable)
        .await?;
    if !lock_thread(&mut tx, thread_id).await? {
        return Err(OnboardingError::Storage(DbError::Message(
            "thread not found".to_owned(),
        )));
    }
    let has_run: bool =
        sqlx::query_scalar(r#"SELECT EXISTS (SELECT 1 FROM runs WHERE "botId" = $1)"#)
            .bind(bot_id)
            .fetch_one(&mut *tx)
            .await?;
    if has_run {
        tx.commit().await?;
        return Ok(None);
    }
    let run_id = insert_task_run(
        &mut tx,
        key.as_ref(),
        space_id,
        user_id,
        bot_id,
        thread_id,
        prompt,
        "created",
        None,
        None,
    )
    .await?;
    tx.commit().await?;
    Ok(Some(run_id))
}

/// Q1/Q2 (TS `promptFocus` transaction): post the focus choice unless
/// the chat already asks — a person's message, a `choice`/`ask` block
/// anywhere in the thread, or a live `created` intro run. The card
/// does not make the chat unread. Returns whether a card was posted.
#[allow(clippy::too_many_arguments)]
pub async fn prompt_focus(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    thread_id: &str,
    options: &[(&str, &str, &str)],
) -> Result<bool> {
    let key = sealing_key(pool, ring, space_id).await?;
    let blocks = json!([{
        "kind": "choice",
        "question": "What do you want me on first?",
        "options": options
            .iter()
            .map(|(id, letter, label)| json!({ "id": id, "letter": letter, "label": label }))
            .collect::<Vec<_>>(),
    }]);
    let mut attempt = 0;
    loop {
        attempt += 1;
        match prompt_focus_once(
            pool, ring, &key, space_id, user_id, bot_id, thread_id, &blocks,
        )
        .await
        {
            Ok(posted) => return Ok(posted),
            Err(error) if attempt < MAX_ATTEMPTS && conflicted(&error) => continue,
            Err(error) => return Err(error),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn prompt_focus_once(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    key: &Option<DataKey>,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    thread_id: &str,
    blocks: &Value,
) -> Result<bool> {
    let (mut tx, _membership) = tenant(space_id, user_id)
        .begin_write(pool, Isolation::Serializable)
        .await?;
    if !lock_thread(&mut tx, thread_id).await? {
        return Err(OnboardingError::Storage(DbError::Message(
            "thread not found".to_owned(),
        )));
    }
    let messages = thread_messages_all(&mut tx, thread_id).await?;
    let mut blocked = false;
    for message in &messages {
        if message.role == "user" {
            blocked = true;
            break;
        }
        let opened = message.opened_blocks(ring, space_id, thread_id)?;
        if stored_blocks(&opened).iter().any(|block| {
            matches!(
                block.get("kind").and_then(Value::as_str),
                Some("choice" | "ask")
            )
        }) {
            blocked = true;
            break;
        }
    }
    if !blocked {
        let intro: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM runs WHERE "threadId" = $1 AND trigger = 'created'
               AND status NOT IN ('failed', 'cancelled') LIMIT 1"#,
        )
        .bind(thread_id)
        .fetch_optional(&mut *tx)
        .await?;
        blocked = intro.is_some();
    }
    if blocked {
        tx.commit().await?;
        return Ok(false);
    }
    let posted = post_in(
        &mut tx,
        key.as_ref(),
        space_id,
        thread_id,
        bot_id,
        blocks,
        false,
        "thread.message.created",
    )
    .await?;
    tx.commit().await?;
    notify_thread(pool, thread_id, posted.event_seq).await;
    Ok(true)
}

/// How `answer_pending_choice` rewrites the card's choice blocks:
/// C2 sets every choice block's answer; D1 sets only unanswered ones.
#[derive(Clone, Debug)]
pub enum ChoiceAnswer {
    Set(String),
    Dismissed,
}

const FOCUS_DISMISSED_ANSWER_ID: &str = "_dismissed";

fn choice_answer_id(block: &Value) -> Option<&str> {
    block
        .get("answerId")
        .and_then(Value::as_str)
        .filter(|answer| !answer.is_empty())
}

/// C2/D1 (TS `answerPendingChoice`): the oldest message (by creation)
/// with an unanswered `choice` block gets the answer on every block
/// the mode covers, plus its `thread.message.updated` event. Returns
/// whether a card was answered.
pub async fn answer_pending_choice(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    thread_id: &str,
    answer: &ChoiceAnswer,
) -> Result<bool> {
    let key = sealing_key(pool, ring, space_id).await?;
    let mut attempt = 0;
    loop {
        attempt += 1;
        match answer_choice_once(
            pool, ring, &key, space_id, user_id, bot_id, thread_id, answer,
        )
        .await
        {
            Ok(claimed) => return Ok(claimed),
            Err(error) if attempt < MAX_ATTEMPTS && conflicted(&error) => continue,
            Err(error) => return Err(error),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn answer_choice_once(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    key: &Option<DataKey>,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    thread_id: &str,
    answer: &ChoiceAnswer,
) -> Result<bool> {
    let (mut tx, _membership) = tenant(space_id, user_id)
        .begin_write(pool, Isolation::Serializable)
        .await?;
    if !lock_thread(&mut tx, thread_id).await? {
        return Err(OnboardingError::Storage(DbError::Message(
            "thread not found".to_owned(),
        )));
    }
    let messages = thread_messages_all(&mut tx, thread_id).await?;
    let mut claimed: Option<(String, ChangedBlocks)> = None;
    for message in &messages {
        let opened = message.opened_blocks(ring, space_id, thread_id)?;
        let pending = stored_blocks(&opened).iter().any(|block| {
            block.get("kind").and_then(Value::as_str) == Some("choice")
                && choice_answer_id(block).is_none()
        });
        if !pending {
            continue;
        }
        let changed = change_blocks(&opened, &message.id, |block| {
            if block.get("kind").and_then(Value::as_str) != Some("choice") {
                return block.clone();
            }
            let answer_id = match answer {
                ChoiceAnswer::Set(option_id) => Some(option_id.as_str()),
                ChoiceAnswer::Dismissed if choice_answer_id(block).is_none() => {
                    Some(FOCUS_DISMISSED_ANSWER_ID)
                }
                ChoiceAnswer::Dismissed => None,
            };
            match answer_id {
                Some(answer_id) => {
                    let mut next = block.clone();
                    if let Some(object) = next.as_object_mut() {
                        object.insert("answerId".to_owned(), json!(answer_id));
                    }
                    next
                }
                None => block.clone(),
            }
        });
        if let Some(changed) = changed {
            claimed = Some((message.id.clone(), changed));
            break;
        }
    }
    let Some((message_id, changed)) = claimed else {
        tx.commit().await?;
        return Ok(false);
    };
    let event_seq = write_changed_in(
        &mut tx,
        key.as_ref(),
        space_id,
        thread_id,
        bot_id,
        &message_id,
        &changed,
    )
    .await?;
    tx.commit().await?;
    notify_thread(pool, thread_id, event_seq).await;
    Ok(true)
}

/// TS onboarding `post`: one bot message in its own transaction, then
/// the realtime notify. Returns the message id.
#[allow(clippy::too_many_arguments)]
pub async fn post_bot_message(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    thread_id: &str,
    blocks: &Value,
    mark_unread: bool,
) -> Result<String> {
    let key = sealing_key(pool, ring, space_id).await?;
    let (mut tx, _membership) = tenant(space_id, user_id)
        .begin_write(pool, Isolation::ReadCommitted)
        .await?;
    if !lock_thread(&mut tx, thread_id).await? {
        return Err(OnboardingError::Storage(DbError::Message(
            "thread not found".to_owned(),
        )));
    }
    let posted = post_in(
        &mut tx,
        key.as_ref(),
        space_id,
        thread_id,
        bot_id,
        blocks,
        mark_unread,
        "thread.message.created",
    )
    .await?;
    tx.commit().await?;
    notify_thread(pool, thread_id, posted.event_seq).await;
    Ok(posted.message_id)
}

/// A1 (TS `assertThreadVisible`): a private thread of another member
/// is `NotFound`; a thread outside the space passes here and is
/// refused by the group resolution that follows.
pub async fn assert_thread_visible(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    thread_id: &str,
) -> Result<()> {
    let (mut tx, _membership) = tenant(space_id, user_id).read(pool).await?;
    let member: Option<Option<String>> = sqlx::query_scalar(
        r#"SELECT "memberUserId" FROM threads WHERE id = $1 AND "spaceId" = $2"#,
    )
    .bind(thread_id)
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    if let Some(Some(member_user)) = member
        && member_user != user_id
    {
        return Err(OnboardingError::NotFound);
    }
    Ok(())
}

/// A2 (TS `getGroupTarget` over the candidate thread's group): the
/// group thread and its member bot ids (not-archived bots only, at
/// least the group minimum). Any mismatch is `NotFound`.
pub async fn resolve_group_for_thread(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    thread_id: &str,
) -> Result<(String, Vec<String>)> {
    let (mut tx, _membership) = tenant(space_id, user_id).read(pool).await?;
    let group_id: Option<Option<String>> =
        sqlx::query_scalar(r#"SELECT "groupId" FROM threads WHERE id = $1 AND "spaceId" = $2"#)
            .bind(thread_id)
            .bind(space_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    let Some(group_id) = group_id else {
        return Err(OnboardingError::NotFound);
    };
    let group_exists: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM chat_groups
                         WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL)"#,
    )
    .bind(&group_id)
    .bind(space_id)
    .fetch_one(&mut *tx)
    .await?;
    if !group_exists {
        return Err(OnboardingError::NotFound);
    }
    let members: Vec<String> = sqlx::query_scalar(
        r#"SELECT m."botId" FROM chat_group_members m
           JOIN bots b ON b.id = m."botId" AND b."archivedAt" IS NULL
           WHERE m."groupId" = $1
           ORDER BY m."createdAt" ASC, m."botId" ASC"#,
    )
    .bind(&group_id)
    .fetch_all(&mut *tx)
    .await?;
    if members.len() < 2 {
        return Err(OnboardingError::NotFound);
    }
    let group_thread: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "groupId" = $1 ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
    )
    .bind(&group_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let group_thread = group_thread.ok_or(OnboardingError::NotFound)?;
    Ok((group_thread, members))
}

/// JS `new URL(url).href` for the endpoints stored here: scheme and
/// host lower-cased, a bare origin gains its `/` path. Unparseable
/// values (no scheme) read as `None`, like the TS `catch`.
fn normalize_endpoint(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (scheme, rest) = trimmed.split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return None;
    }
    let tail = &rest[authority_end..];
    let tail = if tail.is_empty() {
        "/".to_owned()
    } else if tail.starts_with('?') || tail.starts_with('#') {
        // A bare origin with only a query or fragment still gains `/`.
        format!("/{tail}")
    } else {
        tail.to_owned()
    };
    Some(format!(
        "{}://{}{}",
        scheme.to_lowercase(),
        authority.to_lowercase(),
        tail
    ))
}

/// A3 (TS `isMcpPresetConnected` / `mcpPresetCatalogItems`): the
/// person (or their organization) already has an MCP install or
/// enabled server at the preset's endpoint — with a saved credential,
/// unless the preset needs none.
pub async fn preset_connected(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    preset: &PresetDef,
) -> Result<bool> {
    let Some(url) = preset.url else {
        return Ok(false);
    };
    let Some(target) = normalize_endpoint(url) else {
        return Ok(false);
    };
    let (mut tx, _membership) = tenant(space_id, user_id).read(pool).await?;
    let org = space_policy::sharing_organization_id(&mut tx, space_id, user_id).await?;
    let installs: Vec<(String, Option<String>)> = sqlx::query_as(
        r#"SELECT source, "secretId" FROM capability_installs
           WHERE kind = 'mcp'
             AND (("userId" = $1 AND ("spaceId" = $2 OR "allSpaces"
                    OR EXISTS (SELECT 1 FROM capability_install_spaces s
                               WHERE s."installId" = capability_installs.id AND s."spaceId" = $2)))
                  OR ($3::text IS NOT NULL AND "organizationId" = $3))"#,
    )
    .bind(user_id)
    .bind(space_id)
    .bind(org.as_deref())
    .fetch_all(&mut *tx)
    .await?;
    let servers: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        r#"SELECT endpoint, "secretId" FROM mcp_servers
           WHERE enabled AND endpoint IS NOT NULL
             AND (("userId" = $1 AND ("spaceId" = $2 OR "allSpaces"
                    OR EXISTS (SELECT 1 FROM mcp_server_spaces s
                               WHERE s."serverId" = mcp_servers.id AND s."spaceId" = $2)))
                  OR ($3::text IS NOT NULL AND "organizationId" = $3))"#,
    )
    .bind(user_id)
    .bind(space_id)
    .bind(org.as_deref())
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut saved: HashSet<String> = HashSet::new();
    let mut credentialed: HashSet<String> = HashSet::new();
    for (endpoint, secret_id) in installs
        .into_iter()
        .map(|(endpoint, secret)| (Some(endpoint), secret))
        .chain(servers)
    {
        let Some(endpoint) = endpoint else { continue };
        if let Some(normalized) = normalize_endpoint(&endpoint) {
            if secret_id.is_some() {
                credentialed.insert(normalized.clone());
            }
            saved.insert(normalized);
        }
    }
    Ok(if preset.no_auth {
        saved.contains(&target)
    } else {
        credentialed.contains(&target)
    })
}

/// A4's shared half (TS `organizationItemIn` connection lookup): the
/// live organization of this space owns a connected connection under
/// this id, connector and provider (any case).
pub async fn organization_connection(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    connection_id: &str,
    connector_id: &str,
    provider: &str,
) -> Result<Option<String>> {
    let (mut tx, _membership) = tenant(space_id, user_id).read(pool).await?;
    let org = space_policy::sharing_organization_id(&mut tx, space_id, user_id).await?;
    let Some(org) = org else {
        tx.commit().await?;
        return Ok(None);
    };
    let found: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM connections
           WHERE "organizationId" = $1 AND id = $2 AND "connectorId" = $3
             AND lower(provider) = lower($4) AND status = 'connected'"#,
    )
    .bind(&org)
    .bind(connection_id)
    .bind(connector_id)
    .bind(provider)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_normalization() {
        assert_eq!(
            normalize_endpoint("https://mcp.slack.com/mcp").as_deref(),
            Some("https://mcp.slack.com/mcp")
        );
        assert_eq!(
            normalize_endpoint("HTTPS://MCP.Slack.com").as_deref(),
            Some("https://mcp.slack.com/")
        );
        assert_eq!(
            normalize_endpoint("https://example.com?x=1").as_deref(),
            Some("https://example.com/?x=1")
        );
        assert_eq!(normalize_endpoint("not a url"), None);
        assert_eq!(normalize_endpoint(""), None);
        assert_eq!(normalize_endpoint("https://"), None);
    }
}
