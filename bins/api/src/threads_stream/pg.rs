use std::sync::Arc;

use rakazo_contracts::{
    ids::Actor,
    threads_events::{ProductEvent, validate_product_event},
};
use rakazo_db::realtime::Realtime;

use crate::{app::subscribe_target_lookup_failure, conversation_scope::conversation_visible_sql};

use super::{EventBatch, EventSource, SourceFuture, SubscribeError, SubscribeFeed};

/// Postgres `events` replay source (H8; TS `followThreadEvents` +
/// `notifications/realtime.ts`): the process-shared realtime
/// listener (MSG-24) wakes this thread's follower; payloads are
/// always re-read from the `events` table in batches of 200 past
/// the last inspected sequence. The listener's catch-up payload
/// after a reconnect wakes the follower too (Z4).
pub struct PgEventSource {
    pool: sqlx::PgPool,
    realtime: Arc<Realtime>,
    ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
}

/// TS catch-up batch (`eventsAfter` limit in event-stream.ts).
const PG_EVENT_BATCH: i64 = 200;

impl PgEventSource {
    pub fn new(
        pool: sqlx::PgPool,
        realtime: Arc<Realtime>,
        ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    ) -> Self {
        Self {
            pool,
            realtime,
            ring,
        }
    }

    async fn fetch_after(
        &self,
        actor: Option<&Actor>,
        thread_id: &str,
        cursor: i64,
    ) -> Result<EventBatch, SubscribeError> {
        use rakazo_db::content_read::{ContentReadError, ContentSource, open_json};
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
                let payload = match open_json(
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
            // Subscribe BEFORE the snapshot query: a commit
            // racing the query arrives by NOTIFY wakeup and is
            // picked up by the follow loop's re-query.
            let subscription = self.realtime.subscribe(&format!("thread:{thread_id}"));
            let replay = self.fetch_after(actor, thread_id, cursor).await?;
            Ok((replay, SubscribeFeed::Realtime(subscription)))
        })
    }
}
