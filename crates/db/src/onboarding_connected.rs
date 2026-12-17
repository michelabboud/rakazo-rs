//! Flipping app cards to connected (ACC-8 A5-A10), split from
//! `onboarding_chat` for the file-size ratchet. TS source:
//! apps/api/src/account/onboarding.ts (`markAppConnected`).

use std::collections::{HashMap, HashSet};

use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use sqlx::{PgPool, Row};

use rakazo_auth::content_crypto::DataKey;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::app_connect::connected_app_block;

use crate::chat_blocks::{
    ChangedBlocks, StoredMessage, change_blocks, lock_thread, notify_thread, wake_run,
    write_changed_in,
};
use crate::error::DbError;
use crate::onboarding_chat::{
    MAX_ATTEMPTS, OnboardingError, Result, conflicted, insert_task_run, sealing_key, tenant,
};
use crate::system_tx::Isolation;

/// A5-A10's resolved inputs (the handler checked A1-A4 already).
#[derive(Clone, Debug)]
pub struct MarkConnected {
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub thread_id: String,
    pub chat_bot_ids: Vec<String>,
    pub connector_id: String,
    /// The connected app's catalog slug (or the provider as given).
    pub slug: String,
    /// The connected app's display name, for the follow-up prompt.
    pub name: String,
    /// The shared connection this call resolves, when any.
    pub shared_id: Option<String>,
    pub message_id: Option<String>,
    pub default_connector_id: String,
}

/// One owned origin run (A6).
#[derive(Clone, Debug)]
struct OriginRun {
    bot_id: String,
    status: String,
    trigger: String,
    source: Option<SourceMessage>,
}

#[derive(Clone, Debug)]
struct SourceMessage {
    id: String,
    role: String,
    author_user_id: Option<String>,
    thread_id: String,
}

/// A6/A7: a block carrying another shared connection than this call's
/// stays unchanged (absent matches absent; JSON null matches nothing).
fn org_connection_differs(block: &Value, shared_id: &Option<String>) -> bool {
    match (block.get("organizationConnectionId"), shared_id) {
        (None, None) => false,
        (Some(Value::String(id)), Some(shared)) => id != shared,
        (Some(Value::String(_)), None) => true,
        (Some(_), _) => true,
        (None, Some(_)) => true,
    }
}

/// A5-A10 (TS `markAppConnected` transaction): flip the open cards of
/// the resolved app to connected across the bounded message reads,
/// start one follow-up run per bot behind a confirmed request, then
/// notify and wake after the commit. Two authorizations finishing
/// together on one message both land: the thread row lock serializes
/// them and the second reads the first's write.
pub async fn mark_app_connected(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    args: &MarkConnected,
) -> Result<()> {
    let key = sealing_key(pool, ring, &args.space_id).await?;
    crate::public_tasks::ensure_run_schema(pool).await?;
    let mut attempt = 0;
    loop {
        attempt += 1;
        match mark_connected_once(pool, ring, &key, args).await {
            Ok(()) => return Ok(()),
            Err(error) if attempt < MAX_ATTEMPTS && conflicted(&error) => continue,
            Err(error) => return Err(error),
        }
    }
}

async fn mark_connected_once(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    key: &Option<DataKey>,
    args: &MarkConnected,
) -> Result<()> {
    let (mut tx, _membership) = tenant(&args.space_id, &args.user_id)
        .begin_write(pool, Isolation::Serializable)
        .await?;
    if !lock_thread(&mut tx, &args.thread_id).await? {
        return Err(OnboardingError::Storage(DbError::Message(
            "thread not found".to_owned(),
        )));
    }
    // A5: first 100, latest 200, and the named message; each once,
    // newest seq first.
    let mut by_id: HashMap<String, StoredMessage> = HashMap::new();
    let mut absorb = |rows: Vec<StoredMessage>| {
        for row in rows {
            by_id.entry(row.id.clone()).or_insert(row);
        }
    };
    if let Some(message_id) = &args.message_id {
        let own: Vec<StoredMessage> = sqlx::query(
            r#"SELECT id, seq, role, "botId", "runId", "authorUserId", blocks
               FROM messages WHERE id = $1 AND "threadId" = $2"#,
        )
        .bind(message_id)
        .bind(&args.thread_id)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(crate::chat_blocks::row_to_message)
        .collect::<std::result::Result<Vec<_>, DbError>>()?;
        absorb(own);
    }
    for order in ["DESC", "ASC"] {
        let take = if order == "DESC" { 200 } else { 100 };
        let sql = sqlx::AssertSqlSafe(format!(
            r#"SELECT id, seq, role, "botId", "runId", "authorUserId", blocks
               FROM messages WHERE "threadId" = $1 ORDER BY seq {order} LIMIT $2"#
        ));
        let rows = sqlx::query(sql)
            .bind(&args.thread_id)
            .bind(take)
            .fetch_all(&mut *tx)
            .await?
            .iter()
            .map(crate::chat_blocks::row_to_message)
            .collect::<std::result::Result<Vec<_>, DbError>>()?;
        absorb(rows);
    }
    let mut messages: Vec<StoredMessage> = by_id.into_values().collect();
    messages.sort_by(|a, b| b.seq.cmp(&a.seq).then_with(|| b.id.cmp(&a.id)));

    // A6: the runs behind these messages that this person owns in this
    // chat, on bots that are not archived.
    let chat_bots: HashSet<&str> = args.chat_bot_ids.iter().map(String::as_str).collect();
    let run_ids: Vec<String> = messages
        .iter()
        .filter_map(|message| {
            if message
                .bot_id
                .as_deref()
                .is_some_and(|bot| chat_bots.contains(bot))
            {
                message.run_id.clone()
            } else {
                None
            }
        })
        .collect();
    let mut runs: HashMap<String, OriginRun> = HashMap::new();
    if !run_ids.is_empty() {
        let rows = sqlx::query(
            r#"SELECT r.id, r."botId", r.status, r.trigger,
                      sm.id AS "src_id", sm.role AS "src_role",
                      sm."authorUserId" AS "src_author", sm."threadId" AS "src_thread"
               FROM runs r
               LEFT JOIN messages sm ON sm.id = r."sourceMessageId"
               JOIN bots b ON b.id = r."botId" AND b."archivedAt" IS NULL
               WHERE r.id = ANY($1) AND r."spaceId" = $2 AND r."userId" = $3
                 AND r."botId" = ANY($4) AND r."threadId" = $5"#,
        )
        .bind(&run_ids)
        .bind(&args.space_id)
        .bind(&args.user_id)
        .bind(&args.chat_bot_ids)
        .bind(&args.thread_id)
        .fetch_all(&mut *tx)
        .await?;
        for row in &rows {
            let id: String = row.try_get("id")?;
            let source = row
                .try_get::<Option<String>, _>("src_id")?
                .map(|src_id| SourceMessage {
                    id: src_id,
                    role: row.try_get("src_role").unwrap_or_default(),
                    author_user_id: row.try_get("src_author").unwrap_or_default(),
                    thread_id: row.try_get("src_thread").unwrap_or_default(),
                });
            runs.insert(
                id,
                OriginRun {
                    bot_id: row.try_get("botId")?,
                    status: row.try_get("status")?,
                    trigger: row.try_get("trigger")?,
                    source,
                },
            );
        }
    }

    // A6/A7: which messages change, and under which bot.
    struct Change {
        message_id: String,
        requesting_bot_id: String,
        origin: Option<OriginRun>,
        changed: ChangedBlocks,
    }
    let mut changes: Vec<Change> = Vec::new();
    for message in &messages {
        let requesting_bot_id = message
            .bot_id
            .clone()
            .unwrap_or_else(|| args.bot_id.clone());
        if !chat_bots.contains(requesting_bot_id.as_str()) {
            continue;
        }
        let origin = match &message.run_id {
            Some(run_id) => runs.get(run_id).cloned(),
            None => None,
        };
        if message.run_id.is_some()
            && origin.as_ref().map(|o| o.bot_id.as_str()) != Some(requesting_bot_id.as_str())
        {
            continue;
        }
        let opened = message.opened_blocks(ring, &args.space_id, &args.thread_id)?;
        let changed = change_blocks(&opened, &message.id, |block| {
            if block.get("kind").and_then(Value::as_str) == Some("app_connect")
                && org_connection_differs(block, &args.shared_id)
            {
                return block.clone();
            }
            connected_app_block(
                block,
                &args.connector_id,
                &args.slug,
                &args.default_connector_id,
            )
        });
        if let Some(changed) = changed {
            changes.push(Change {
                message_id: message.id.clone(),
                requesting_bot_id,
                origin,
                changed,
            });
        }
    }

    // A8/A9/A10: write the changes (a confirmed request unlocks the
    // other bots' cards too) and queue follow-ups.
    let confirmed_request = changes.iter().any(|change| {
        args.message_id.as_deref() == Some(change.message_id.as_str())
            && change.requesting_bot_id == args.bot_id
            && change.origin.is_some()
    });
    let prompt = rakazo_core::bot_intro::app_connected_prompt(&args.name);
    let mut seen_requests: HashSet<String> = HashSet::new();
    let mut follow_ups: Vec<String> = Vec::new();
    let mut event_seqs: Vec<i32> = Vec::new();
    for change in &changes {
        if change.requesting_bot_id != args.bot_id && !confirmed_request {
            continue;
        }
        let newest = !seen_requests.contains(&change.requesting_bot_id);
        if change.origin.is_some() {
            seen_requests.insert(change.requesting_bot_id.clone());
        }
        if confirmed_request
            && newest
            && let Some(origin) = &change.origin
            && (origin.trigger == "user" || origin.trigger == "follow_up")
            && origin.status != "cancelled"
            && origin.status != "failed"
        {
            let source_message_id = origin.source.as_ref().and_then(|source| {
                if source.role == "user"
                    && source.author_user_id.as_deref() == Some(args.user_id.as_str())
                    && source.thread_id == args.thread_id
                {
                    Some(source.id.clone())
                } else {
                    None
                }
            });
            let nonce = format!("app-connected:{}", change.message_id);
            let run_id = insert_task_run(
                &mut tx,
                key.as_ref(),
                &args.space_id,
                &args.user_id,
                &change.requesting_bot_id,
                &args.thread_id,
                &prompt,
                "follow_up",
                Some(&nonce),
                source_message_id.as_deref(),
            )
            .await?;
            follow_ups.push(run_id);
        }
        let event_seq = write_changed_in(
            &mut tx,
            key.as_ref(),
            &args.space_id,
            &args.thread_id,
            &change.requesting_bot_id,
            &change.message_id,
            &change.changed,
        )
        .await?;
        event_seqs.push(event_seq);
    }
    tx.commit().await?;
    for event_seq in event_seqs {
        notify_thread(pool, &args.thread_id, event_seq).await;
    }
    for run_id in &follow_ups {
        wake_run(pool, run_id).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn org_differs_rules() {
        let shared = Some("conn1".to_owned());
        let mine = json!({ "organizationConnectionId": "conn1" });
        let other = json!({ "organizationConnectionId": "conn2" });
        let absent = json!({});
        let null = json!({ "organizationConnectionId": null });
        assert!(!org_connection_differs(&mine, &shared));
        assert!(org_connection_differs(&other, &shared));
        assert!(org_connection_differs(&absent, &shared));
        assert!(org_connection_differs(&null, &shared));
        assert!(!org_connection_differs(&absent, &None));
        assert!(org_connection_differs(&mine, &None));
        assert!(org_connection_differs(&null, &None));
    }
}
