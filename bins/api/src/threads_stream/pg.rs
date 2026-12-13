use std::{collections::HashMap, sync::Arc, time::Duration};

use rakazo_contracts::{
    ids::Actor,
    threads_events::{ProductEvent, validate_product_event},
};
use tokio::sync::{Mutex, broadcast};

use crate::{app::subscribe_target_lookup_failure, conversation_scope::conversation_visible_sql};

use super::{EventBatch, EventSource, SourceFuture, SubscribeError, SubscribeFeed};

/// Postgres `events` replay source (H8; TS `followThreadEvents` +
/// `notifications/realtime.ts`): a dedicated LISTEN connection on
/// `rakazo_events` demultiplexes `{topic:"thread:<id>",payload:"{cursor}"}`
/// notifications into per-thread wakeups; payloads themselves are always
/// re-read from the `events` table in batches of 200 past the last inspected
/// sequence. A later notification catches up from a missed wake.
pub struct PgEventSource {
    pool: sqlx::PgPool,
    realtime_pool: sqlx::PgPool,
    ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    wakes: Arc<Mutex<HashMap<String, broadcast::Sender<()>>>>,
    demux_started: std::sync::Once,
}

/// TS catch-up batch (`eventsAfter` limit in event-stream.ts).
const PG_EVENT_BATCH: i64 = 200;
/// Per-thread wakeup channel capacity; wakes coalesce (a backlog is
/// found by re-query, not by counting pings).
const PG_WAKE_CAPACITY: usize = 64;

impl PgEventSource {
    pub fn new(
        pool: sqlx::PgPool,
        realtime_pool: sqlx::PgPool,
        ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    ) -> Self {
        Self {
            pool,
            realtime_pool,
            ring,
            wakes: Arc::new(Mutex::new(HashMap::new())),
            demux_started: std::sync::Once::new(),
        }
    }

    fn ensure_demux(&self) {
        let wakes = Arc::clone(&self.wakes);
        let realtime_pool = self.realtime_pool.clone();
        self.demux_started.call_once(move || {
            tokio::spawn(async move {
                while !realtime_pool.is_closed() {
                    if Self::demux(&wakes, &realtime_pool).await.is_err()
                        && !realtime_pool.is_closed()
                    {
                        tracing::warn!("realtime listener disconnected");
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            });
        });
    }

    async fn demux(
        wakes: &Arc<Mutex<HashMap<String, broadcast::Sender<()>>>>,
        realtime_pool: &sqlx::PgPool,
    ) -> Result<(), sqlx::Error> {
        let mut listener = sqlx::postgres::PgListener::connect_with(realtime_pool).await?;
        listener.listen("rakazo_events").await?;
        loop {
            let notification = listener.recv().await?;
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(notification.payload())
            else {
                continue;
            };
            let Some(topic) = parsed.get("topic").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(thread_id) = topic.strip_prefix("thread:") else {
                continue;
            };
            let senders = wakes.lock().await;
            if let Some(sender) = senders.get(thread_id) {
                let _ = sender.send(());
            }
        }
    }

    async fn fetch_after(
        &self,
        actor: Option<&Actor>,
        thread_id: &str,
        cursor: i64,
    ) -> Result<EventBatch, SubscribeError> {
        use rakazo_db::content_read::{ContentReadError, ContentSource, open_event_payload};
        use sqlx::Row;
        let actor = actor.ok_or(SubscribeError::ThreadNotFound)?;
        let mut out = Vec::new();
        let mut after = i32::try_from(cursor).unwrap_or(i32::MAX);
        loop {
            let rows = sqlx::query(concat!(
                r#"SELECT e.id, e."spaceId", e."botId", e.seq, e.type, e.payload, e."runId", e."createdAt"
                   FROM events e JOIN threads t ON t.id = e."threadId" AND t."spaceId" = e."spaceId"
                   WHERE t.id = $1 AND e.seq > $2 AND "#,
                conversation_visible_sql!("$4", "$5", "FALSE"),
                " ORDER BY e.seq ASC LIMIT $3",
            ))
            .bind(thread_id)
            .bind(after)
            .bind(PG_EVENT_BATCH)
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(|_| {
                tracing::warn!("thread event replay storage unavailable");
                SubscribeError::StorageUnavailable
            })?;
            let exhausted = (rows.len() as i64) < PG_EVENT_BATCH;
            for row in &rows {
                after = row
                    .try_get("seq")
                    .map_err(subscribe_target_lookup_failure)?;
                let type_name: String = row
                    .try_get("type")
                    .map_err(subscribe_target_lookup_failure)?;
                let Ok(type_) = serde_json::from_value(serde_json::Value::String(type_name)) else {
                    tracing::warn!("skipping event with unknown type");
                    continue;
                };
                let id: String = row.try_get("id").map_err(subscribe_target_lookup_failure)?;
                let payload = match open_event_payload(
                    ContentSource::Pool(&self.pool),
                    self.ring.as_deref(),
                    actor.space_id.as_str(),
                    &rakazo_auth::content_crypto::ContentLocation {
                        table: "events".into(),
                        column: "payload".into(),
                        row_id: id.clone(),
                        owner: thread_id.into(),
                    },
                    row.try_get("payload")
                        .map_err(subscribe_target_lookup_failure)?,
                )
                .await
                {
                    Ok(payload) => payload,
                    Err(ContentReadError::Unreadable) => {
                        tracing::warn!(event_id = %id, "skipping event with unreadable payload");
                        continue;
                    }
                    Err(ContentReadError::MissingKeyRing | ContentReadError::Storage) => {
                        return Err(SubscribeError::StorageUnavailable);
                    }
                };
                let created_at = match crate::pg_timestamp::utc_timestamp(row, "createdAt") {
                    Ok(timestamp) => crate::store_pg::iso_of(timestamp),
                    Err(_) => {
                        tracing::warn!(
                            seq = after,
                            "skipping event with unreadable creation timestamp"
                        );
                        continue;
                    }
                };
                let event = ProductEvent {
                    id,
                    space_id: actor.space_id.as_str().to_owned(),
                    thread_id: thread_id.to_owned(),
                    bot_id: row
                        .try_get("botId")
                        .map_err(subscribe_target_lookup_failure)?,
                    seq: i64::from(after),
                    type_,
                    run_id: row
                        .try_get("runId")
                        .map_err(subscribe_target_lookup_failure)?,
                    created_at,
                    payload,
                };
                if !event.payload.is_object() || validate_product_event(&event).is_err() {
                    tracing::warn!(event_id = %event.id, "skipping event with unreadable payload");
                    continue;
                }
                out.push(event);
            }
            if exhausted {
                return Ok(EventBatch {
                    events: out,
                    scanned_through: i64::from(after).max(cursor),
                });
            }
        }
    }
}

impl EventSource for PgEventSource {
    fn events_after<'a>(
        &'a self,
        actor: Option<&'a Actor>,
        thread_id: &'a str,
        cursor: i64,
    ) -> SourceFuture<'a, Result<EventBatch, SubscribeError>> {
        Box::pin(self.fetch_after(actor, thread_id, cursor))
    }

    fn subscribe<'a>(
        &'a self,
        actor: Option<&'a Actor>,
        thread_id: &'a str,
        cursor: i64,
    ) -> SourceFuture<'a, Result<(EventBatch, SubscribeFeed), SubscribeError>> {
        Box::pin(async move {
            self.ensure_demux();
            // Register the wakeup receiver BEFORE the snapshot query:
            // a commit racing the query arrives by NOTIFY wakeup and is
            // picked up by the follow loop's re-query.
            let receiver = {
                let mut wakes = self.wakes.lock().await;
                wakes
                    .entry(thread_id.to_owned())
                    .or_insert_with(|| broadcast::channel(PG_WAKE_CAPACITY).0)
                    .subscribe()
            };
            let replay = self.fetch_after(actor, thread_id, cursor).await?;
            Ok((replay, SubscribeFeed::Wake(receiver)))
        })
    }
}
