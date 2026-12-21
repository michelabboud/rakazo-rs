//! Live status cards (MSG-23): the state computation half —
//! what the card shows (TS `work()`/`latestStep`), the step
//! cache, and whose cards a thread change concerns. The
//! token tables and statements live in `work_activity`.

use std::collections::{HashMap, VecDeque};

use chrono::{DateTime, Utc};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::work_activity::{WorkActivityRow, WorkActivityState};
use rakazo_core::runs::run_state::{
    BACKGROUND_HELPER_TRIGGER, is_background_run_trigger, is_run_waiting_on_user,
};
use rakazo_core::search_text::{display_name, truncate_plain_text};
use serde_json::Value;
use sqlx::{PgPool, Row};

use crate::content_read::{ContentSource, open_json};
use crate::error::Result;
use crate::system_tx::{self, Isolation};

/// TS `WORK_ACTIVITY_ROWS`: the card's height fits this many
/// rows; the count covers the rest.
pub const WORK_ACTIVITY_ROWS: usize = 4;
const LINE_MAX_CHARS: usize = 120;
const STEP_PAGE_SIZE: i64 = 50;
const STEP_PAGES: usize = 10;
const STEP_CACHE_SIZE: usize = 1_000;
/// A run that ended this recently may be the change its
/// owner's card has yet to show (TS `JUST_ENDED_MS`).
const JUST_ENDED_MS: i64 = 10 * 60_000;

/// Active run statuses (TS `ACTIVE_RUN_STATUSES`).
const ACTIVE_STATUSES: [&str; 5] = [
    "queued",
    "leased",
    "running",
    "waiting_input",
    "waiting_takeover",
];

/// Each run's newest progress read and the step it showed, so
/// later updates read only what is new (TS `steps`): oldest
/// first out once the cache is full.
#[derive(Debug, Default)]
pub struct StepCache {
    entries: HashMap<String, (i64, String)>,
    order: VecDeque<String>,
}

impl StepCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, run_id: &str) -> Option<(i64, String)> {
        self.entries.get(run_id).cloned()
    }

    pub fn put(&mut self, run_id: &str, seq: i64, line: String) {
        if self
            .entries
            .insert(run_id.to_owned(), (seq, line))
            .is_none()
        {
            self.order.push_back(run_id.to_owned());
        } else if let Some(pos) = self.order.iter().position(|id| id == run_id) {
            let id = self.order.remove(pos).expect("indexed");
            self.order.push_back(id);
        }
        while self.entries.len() > STEP_CACHE_SIZE {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

/// One active run as the state query reads it.
#[derive(Debug, Clone)]
struct RawRun {
    id: String,
    status: String,
    trigger: Option<String>,
    created_at: DateTime<Utc>,
    space_id: String,
    thread_id: String,
    bot_id: String,
    bot_name: Option<String>,
    group_id: Option<String>,
}

/// One chat's shown row before lines: the newest run of the
/// thread+bot pair, waiting when any of its runs waits.
#[derive(Debug, Clone)]
struct GroupedRun {
    run: RawRun,
    waiting: bool,
}

async fn load_active_runs(pool: &PgPool, user_id: &str) -> Result<Vec<RawRun>> {
    let mut tx = system_tx::begin(
        pool,
        "read a user's work in progress",
        Isolation::ReadCommitted,
    )
    .await?;
    let rows = sqlx::query(
        r#"SELECT r.run_id AS id, r.status, r.trigger, r.created_at,
                  r.space_id, r.thread_id, r.bot_id, b.name AS bot_name,
                  t."groupId" AS group_id
           FROM rakazo_runs r
           LEFT JOIN bots b ON b.id = r.bot_id
           LEFT JOIN threads t ON t.id = r.thread_id
           WHERE r.user_id = $1 AND r.status = ANY($2)
           ORDER BY r.created_at DESC, r.run_id DESC"#,
    )
    .bind(user_id)
    .bind(ACTIVE_STATUSES)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(RawRun {
            id: row.try_get("id")?,
            status: row.try_get("status")?,
            trigger: row.try_get("trigger")?,
            created_at: row.try_get("created_at")?,
            space_id: row
                .try_get::<Option<String>, _>("space_id")?
                .unwrap_or_default(),
            thread_id: row.try_get("thread_id")?,
            bot_id: row.try_get("bot_id")?,
            bot_name: row.try_get("bot_name")?,
            group_id: row.try_get("group_id")?,
        });
    }
    Ok(out)
}

/// TS `work()`'s grouping: one row per bot in a chat (a
/// continuation is the same work), background triggers and
/// helper runs skipped, a waiting run outranking the newest
/// beside it. Returns the shown rows and every counted run's
/// start.
fn group_runs(runs: Vec<RawRun>) -> (Vec<GroupedRun>, Vec<DateTime<Utc>>) {
    let mut shown: Vec<GroupedRun> = Vec::new();
    let mut index_by_key: HashMap<String, usize> = HashMap::new();
    let mut started: Vec<DateTime<Utc>> = Vec::new();
    for run in runs {
        // Background work, and a bot's helpers working for it
        // in hidden threads, are not more bots.
        if is_background_run_trigger(run.trigger.as_deref())
            || run.trigger.as_deref() == Some(BACKGROUND_HELPER_TRIGGER)
        {
            continue;
        }
        started.push(run.created_at);
        let key = format!("{}:{}", run.thread_id, run.bot_id);
        match index_by_key.get(&key) {
            None => {
                index_by_key.insert(key, shown.len());
                shown.push(GroupedRun {
                    waiting: is_run_waiting_on_user(Some(&run.status)),
                    run,
                });
            }
            Some(&index) => {
                if is_run_waiting_on_user(Some(&run.status)) {
                    shown[index].waiting = true;
                }
            }
        }
    }
    (shown, started)
}

/// How many chats of this person's are at work (TS `register`'s
/// count gate): the grouped row count, no lines read.
pub async fn work_count(pool: &PgPool, user_id: &str) -> Result<i64> {
    let runs = load_active_runs(pool, user_id).await?;
    let (shown, _) = group_runs(runs);
    Ok(shown.len() as i64)
}

/// The user's work as the card shows it, and when its oldest
/// and newest shown work began (TS `work()`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkSnapshot {
    pub state: WorkActivityState,
    pub since: Option<DateTime<Utc>>,
    pub newest: Option<DateTime<Utc>>,
}

/// Read the full snapshot, latest steps included.
pub async fn work_snapshot(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    user_id: &str,
    steps: &mut StepCache,
) -> Result<WorkSnapshot> {
    let runs = load_active_runs(pool, user_id).await?;
    let (shown, started) = group_runs(runs);
    let waiting_count = shown.iter().filter(|run| run.waiting).count() as i64;
    // Waiting rows first, then the others, each in newest-first
    // encounter order.
    let ordered: Vec<&GroupedRun> = shown
        .iter()
        .filter(|run| run.waiting)
        .chain(shown.iter().filter(|run| !run.waiting))
        .collect();
    let mut rows = Vec::with_capacity(WORK_ACTIVITY_ROWS.min(ordered.len()));
    for grouped in ordered.iter().take(WORK_ACTIVITY_ROWS) {
        let run = &grouped.run;
        let line = if grouped.waiting {
            String::new()
        } else {
            latest_step(pool, ring, run, steps).await
        };
        rows.push(WorkActivityRow {
            status: if grouped.waiting {
                "waiting"
            } else {
                "working"
            }
            .to_owned(),
            title: display_name(run.bot_name.as_deref().unwrap_or(""), "Bot"),
            line,
            space_id: run.space_id.clone(),
            bot_id: if run.group_id.is_some() {
                None
            } else {
                Some(run.bot_id.clone())
            },
            group_id: run.group_id.clone(),
        });
    }
    Ok(WorkSnapshot {
        state: WorkActivityState {
            count: shown.len() as i64,
            waiting: waiting_count,
            rows,
        },
        since: started.iter().min().copied(),
        newest: started.iter().max().copied(),
    })
}

/// The newest step line of one run (TS `latestStep`): progress
/// events newest first in pages of 50, at most 10 pages,
/// remembering per run the last sequence read so later reads
/// only look at newer events. An empty step text clears the
/// line. Unreadable payloads are skipped.
async fn latest_step(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    run: &RawRun,
    steps: &mut StepCache,
) -> String {
    let known = steps.get(&run.id);
    let mut line = known
        .as_ref()
        .map(|(_, line)| line.clone())
        .unwrap_or_default();
    let mut newest = known.as_ref().map(|(seq, _)| *seq);
    let known_seq = newest;
    let mut before: Option<i64> = None;
    for page in 0..STEP_PAGES {
        let rows = sqlx::query(
            r#"SELECT id, "spaceId" AS space_id, seq, payload FROM events
               WHERE "runId" = $1 AND type = 'thread.progress'
                 AND ($2::bigint IS NULL OR seq > $2)
                 AND ($3::bigint IS NULL OR seq < $3)
               ORDER BY seq DESC LIMIT $4"#,
        )
        .bind(&run.id)
        .bind(known_seq)
        .bind(before)
        .bind(STEP_PAGE_SIZE)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        if page == 0
            && newest == known_seq
            && let Some(first) = rows.first()
        {
            newest = first.try_get::<i32, _>("seq").ok().map(i64::from);
        }
        let mut found: Option<String> = None;
        for row in &rows {
            let Ok(payload) = open_event_payload(pool, ring, &run.thread_id, row).await else {
                continue;
            };
            if payload.get("activity").and_then(Value::as_bool) == Some(true)
                && let Some(text) = payload.get("text").and_then(Value::as_str)
            {
                found = Some(text.to_owned());
                break;
            }
        }
        if let Some(text) = found {
            // An empty step is the bot clearing its last one.
            let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
            line = truncate_plain_text(&collapsed, LINE_MAX_CHARS);
            break;
        }
        if (rows.len() as i64) < STEP_PAGE_SIZE {
            break;
        }
        before = rows
            .last()
            .and_then(|row| row.try_get::<i32, _>("seq").ok())
            .map(i64::from);
        if before.is_none() {
            break;
        }
    }
    if let Some(seq) = newest {
        steps.put(&run.id, seq, line.clone());
    }
    line
}

async fn open_event_payload(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    thread_id: &str,
    row: &sqlx::postgres::PgRow,
) -> std::result::Result<Value, ()> {
    let id: String = row.try_get("id").map_err(|_| ())?;
    let space_id: String = row.try_get("space_id").map_err(|_| ())?;
    let payload: Value = row.try_get("payload").map_err(|_| ())?;
    open_json(
        ContentSource::Pool(pool),
        ring,
        &space_id,
        &rakazo_auth::content_crypto::ContentLocation {
            table: "events".into(),
            column: "payload".into(),
            row_id: id,
            owner: thread_id.to_owned(),
        },
        payload,
    )
    .await
    .map_err(|_| ())
}

/// The people a thread change concerns (TS `threadChanged`):
/// whose runs there are active or were updated in the last
/// 10 minutes.
pub async fn concerned_users(
    pool: &PgPool,
    thread_id: &str,
    now: DateTime<Utc>,
) -> Result<Vec<String>> {
    let mut tx = system_tx::begin(
        pool,
        "find whose work a thread change touches",
        Isolation::ReadCommitted,
    )
    .await?;
    let rows = sqlx::query(
        r#"SELECT DISTINCT user_id FROM rakazo_runs
           WHERE thread_id = $1
             AND (status = ANY($2) OR updated_at >= $3)"#,
    )
    .bind(thread_id)
    .bind(ACTIVE_STATUSES)
    .bind(now - chrono::Duration::milliseconds(JUST_ENDED_MS))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        if let Ok(Some(user)) = row.try_get::<Option<String>, _>("user_id") {
            out.push(user);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_cache_evicts_oldest_first() {
        let mut cache = StepCache::new();
        for i in 0..1_005_i64 {
            cache.put(&format!("run-{i}"), i, String::new());
        }
        assert!(cache.get("run-0").is_none());
        assert!(cache.get("run-1004").is_some());
        // Re-putting refreshes recency.
        let mut cache = StepCache::new();
        for i in 0..STEP_CACHE_SIZE as i64 {
            cache.put(&format!("run-{i}"), i, String::new());
        }
        cache.put("run-0", 9_999, "fresh".to_owned());
        cache.put("run-new", 1, String::new());
        assert_eq!(cache.get("run-0").map(|(seq, _)| seq), Some(9_999));
        assert!(cache.get("run-1").is_none());
    }
}
