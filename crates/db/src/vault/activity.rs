//! The record of every vault use (TS
//! `vault-activity.ts`): a bot being handed one item's
//! value is audited, never the value; the owner reads
//! an item's uses back, with twin rows merged.

use std::collections::HashMap;

use serde_json::{Map, Value};
use sqlx::PgPool;

use rakazo_contracts::bots_secrets::{VAULT_ACTIVITY_LIMIT, VaultUse, VaultUseChat};

use crate::audit_events::{AuditActor, AuditEvent, AuditTarget};

use super::access::VaultItemUse;
use super::items::vault_item_id;
use super::{BotSecretScope, Result};

/// One vault use to record (TS `recordVaultItemUse`
/// input).
pub struct VaultUseInput {
    pub bot_id: String,
    pub bot_name: String,
    pub space_id: String,
    pub user_id: String,
    pub run_id: Option<String>,
    pub thread_id: Option<String>,
    pub tool: String,
    pub item: VaultItemUse,
    pub site: Option<String>,
}

/// Record that the vault gave a bot one item's value;
/// never the value, and never throws (TS
/// `tryRecordAuditEvent`).
pub async fn record_vault_item_use(pool: &PgPool, use_: &VaultUseInput) -> bool {
    let mut metadata = Map::new();
    metadata.insert("tool".to_string(), Value::String(use_.tool.clone()));
    metadata.insert(
        "scope".to_string(),
        Value::String(if use_.item.space_id.is_some() {
            "space".to_string()
        } else {
            "account".to_string()
        }),
    );
    metadata.insert("name".to_string(), Value::String(use_.item.name.clone()));
    metadata.insert("kind".to_string(), Value::String(use_.item.kind.clone()));
    if let Some(site) = &use_.site {
        metadata.insert("site".to_string(), Value::String(site.clone()));
    }
    let mut event = AuditEvent::new(
        "credential.used",
        AuditActor::bot(&use_.bot_id, &use_.bot_name),
    );
    event.space_id = Some(use_.space_id.clone());
    event.user_id = Some(use_.user_id.clone());
    event.target = Some(AuditTarget {
        target_type: "vault_credential".to_string(),
        target_id: Some(use_.item.id.clone()),
        target_label: Some(use_.item.name.clone()),
    });
    event.run_id = use_.run_id.clone();
    event.thread_id = use_.thread_id.clone();
    event.metadata = metadata;
    crate::audit_events::record(pool, &event).await
}

struct ActivityRow {
    created_at: chrono::NaiveDateTime,
    actor_id: Option<String>,
    actor_label: Option<String>,
    target_label: Option<String>,
    run_id: Option<String>,
    thread_id: Option<String>,
    metadata: Value,
}

/// An item's uses for its owner (TS `listVaultItemUses`):
/// `None` when the item is not in this vault. Uses sit
/// in audit logs of organizations the owner may not
/// read, so they are found by the item's id only.
pub async fn list_vault_item_uses(
    pool: &PgPool,
    scope: &BotSecretScope,
    name: &str,
) -> Result<Option<Vec<VaultUse>>> {
    let mut conn = pool.acquire().await?;
    let Some(id) = vault_item_id(&mut conn, scope, name).await? else {
        return Ok(None);
    };
    let rows = sqlx::query(
        r#"SELECT "createdAt", "actorId", "actorLabel", "targetLabel",
                  "runId", "threadId", metadata
           FROM audit_events
           WHERE "targetType" = 'vault_credential' AND "targetId" = $1
             AND action = 'credential.used'
           ORDER BY "createdAt" DESC, id DESC
           LIMIT $2"#,
    )
    .bind(&id)
    .bind((VAULT_ACTIVITY_LIMIT * 2) as i64)
    .fetch_all(&mut *conn)
    .await?;
    let mut parsed = Vec::with_capacity(rows.len());
    for row in &rows {
        use sqlx::Row;
        parsed.push(ActivityRow {
            created_at: row.try_get("createdAt").unwrap_or_default(),
            actor_id: row.try_get("actorId").ok(),
            actor_label: row.try_get("actorLabel").ok(),
            target_label: row.try_get("targetLabel").ok(),
            run_id: row.try_get("runId").ok(),
            thread_id: row.try_get("threadId").ok(),
            metadata: row.try_get("metadata").unwrap_or(Value::Null),
        });
    }
    // A guest's use of an account item is written twice
    // at one time, unnamed in the space's organization
    // and in full in their own, so each unnamed row is
    // dropped for one full row of the same moment, bot,
    // run and chat. Unnamed rows never merge two full
    // ones, and an unnamed row with no twin stands.
    let key_of = |row: &ActivityRow| {
        (
            row.created_at,
            row.actor_id.clone(),
            row.run_id.clone(),
            row.thread_id.clone(),
        )
    };
    type TwinKey = (
        chrono::NaiveDateTime,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let mut twins: HashMap<TwinKey, usize> = HashMap::new();
    for row in &parsed {
        if row.target_label.is_some() {
            *twins.entry(key_of(row)).or_default() += 1;
        }
    }
    let mut events: Vec<&ActivityRow> = Vec::new();
    for row in &parsed {
        if row.target_label.is_some() {
            events.push(row);
            continue;
        }
        let key = key_of(row);
        let left = twins.entry(key).or_default();
        if *left > 0 {
            *left -= 1;
        } else {
            events.push(row);
        }
        if events.len() >= VAULT_ACTIVITY_LIMIT {
            break;
        }
    }
    events.truncate(VAULT_ACTIVITY_LIMIT);
    // Only the owner's own chats are named.
    let thread_ids: Vec<String> = {
        let mut ids: Vec<String> = Vec::new();
        for event in &events {
            if let Some(thread_id) = &event.thread_id
                && !ids.contains(thread_id)
            {
                ids.push(thread_id.clone());
            }
        }
        ids
    };
    let mut chats: HashMap<String, VaultUseChat> = HashMap::new();
    if !thread_ids.is_empty() {
        let thread_rows = sqlx::query(
            r#"SELECT t.id AS id, b.name AS bot_name, g.name AS group_name
               FROM threads t
               LEFT JOIN bots b ON b.id = t."botId"
               LEFT JOIN chat_groups g ON g.id = t."groupId"
               WHERE t.id = ANY($1) AND t."userId" = $2"#,
        )
        .bind(&thread_ids)
        .bind(&scope.user_id)
        .fetch_all(&mut *conn)
        .await?;
        for row in &thread_rows {
            use sqlx::Row;
            let title: Option<String> = row
                .try_get::<Option<String>, _>("group_name")
                .ok()
                .flatten()
                .or_else(|| row.try_get::<Option<String>, _>("bot_name").ok().flatten());
            if let (Ok(id), Some(title)) = (row.try_get::<String, _>("id"), title) {
                chats.insert(id, VaultUseChat { title });
            }
        }
    }
    Ok(Some(
        events
            .into_iter()
            .map(|event| {
                let site = event
                    .metadata
                    .get("site")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                VaultUse {
                    at: event
                        .created_at
                        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                        .to_string(),
                    bot_name: event.actor_label.clone().unwrap_or_default(),
                    site,
                    chat: event
                        .thread_id
                        .as_ref()
                        .and_then(|thread_id| chats.get(thread_id))
                        .cloned(),
                }
            })
            .collect(),
    ))
}
