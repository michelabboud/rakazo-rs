//! TS source: ~/projects/rakazo/packages/db/src/bots/roster-changes.ts
//! and ~/projects/rakazo/packages/db/src/spaces/organization-changes.ts.
//!
//! Fire-and-forget roster and organization signals: one `pg_notify` per
//! topic (payload `""`), published after the change commits, riding out
//! a short database outage in the background for up to 15 seconds on
//! connection errors. Past that, one warning names the source (never
//! ids) and the signal is dropped; apps catch up when their stream
//! reopens. A signal never changes the answer of the call that made it.

use std::collections::HashSet;
use std::time::Duration;

use sqlx::PgPool;

const GUEST_ROLE: &str = "guest";
const RETRY_BUDGET: Duration = Duration::from_secs(15);
const RETRY_MIN_DELAY: Duration = Duration::from_millis(250);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(2);

fn roster_topics(spaces: &[&str], users: &[&str]) -> Vec<(String, String)> {
    spaces
        .iter()
        .map(|space| (format!("roster-space:{space}"), String::new()))
        .chain(
            users
                .iter()
                .map(|user| (format!("roster-user:{user}"), String::new())),
        )
        .collect()
}

/// Signal a roster change to the given spaces and people. Spawns the
/// publishing work and returns at once; the caller commits first.
pub fn roster(pool: &PgPool, spaces: &[&str], users: &[&str]) {
    // Each topic retries on its own (TS roster-changes): one failing or
    // slow topic never delays or drops the others.
    for topic in roster_topics(spaces, users) {
        let pool = pool.clone();
        tokio::spawn(async move {
            publish_with_retry(&pool, "roster signal", vec![topic]).await;
        });
    }
}

async fn publish_all(pool: &PgPool, envelopes: &[String]) -> Result<(), sqlx::Error> {
    // Attempt every envelope (TS Promise.all): one failure must not
    // suppress later recipients in the same attempt. The first error is
    // what the retry loop judges.
    let mut first_error: Option<sqlx::Error> = None;
    for envelope in envelopes {
        if let Err(error) = sqlx::query("SELECT pg_notify('rakazo_events', $1)")
            .bind(envelope)
            .execute(pool)
            .await
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Publish the topics, restarting the set on a connection error, with
/// 250 ms doubling to 2 s until the 15 s budget ends. The deadline is
/// checked before every attempt, so a sleep that lands on the deadline
/// never starts another attempt. One warning at give-up, naming the
/// source and never the ids.
async fn publish_with_retry(pool: &PgPool, source: &str, topics: Vec<(String, String)>) {
    let envelopes: Vec<String> = topics
        .iter()
        .map(|(topic, payload)| {
            serde_json::json!({"topic": topic, "payload": payload}).to_string()
        })
        .collect();
    let deadline = tokio::time::Instant::now() + RETRY_BUDGET;
    let mut delay = RETRY_MIN_DELAY;
    let mut last_error: Option<String> = None;
    loop {
        if tokio::time::Instant::now() >= deadline {
            if let Some(error) = &last_error {
                tracing::warn!(class = "notification", source = source, error = %error, "{} not published", source);
            }
            return;
        }
        match publish_all(pool, &envelopes).await {
            Ok(()) => return,
            Err(error) => {
                let now = tokio::time::Instant::now();
                if !is_connection_error(&error) || now >= deadline {
                    tracing::warn!(class = "notification", source = source, error = %error, "{} not published", source);
                    return;
                }
                last_error = Some(error.to_string());
                tokio::time::sleep(delay.min(deadline - now)).await;
                delay = (delay * 2).min(RETRY_MAX_DELAY);
            }
        }
    }
}

fn is_retryable_code(code: Option<&str>) -> bool {
    // TS database-unavailable SQLSTATEs (client.ts), minus Prisma codes:
    // read-only transaction, too many connections, the 57Pxx admin-shutdown
    // family, and the 08xxx connection-exception class.
    matches!(
        code,
        Some(
            "25006" | "53300" | "57P01" | "57P02" | "57P03" | "08000" | "08001" | "08003"
                | "08004" | "08006"
        )
    )
}

fn is_connection_error(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut => true,
        sqlx::Error::Database(db) => is_retryable_code(db.code().as_deref()),
        _ => false,
    }
}

fn dedup_ids(members: Vec<String>, also: &[&str]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in members.into_iter().chain(also.iter().map(|s| (*s).to_owned())) {
        if seen.insert(id.clone()) {
            out.push(id);
        }
    }
    out
}

/// Signal an organization's members (and `also`, such as someone just
/// removed) that its membership may have changed. Spawns the work and
/// returns at once; the caller commits first.
pub fn organization(pool: &PgPool, organization_id: &str, also: &[&str]) {
    let pool = pool.clone();
    let organization_id = organization_id.to_owned();
    let also: Vec<String> = also.iter().map(|s| (*s).to_owned()).collect();
    tokio::spawn(async move {
        let also_refs: Vec<&str> = also.iter().map(String::as_str).collect();
        organization_now(&pool, &organization_id, &also_refs).await;
    });
}

/// The awaited form of [`organization`]: read the members in a system
/// transaction, then publish to each person (guests excluded by the
/// read; `also` ids are signalled as given). The read re-runs on every
/// retry attempt, so a retry never publishes to a stale member list.
/// Returns normally even when publishing ultimately fails (the failure
/// is logged once), matching TS `waitForPublish`.
pub async fn organization_now(pool: &PgPool, organization_id: &str, also: &[&str]) {
    let deadline = tokio::time::Instant::now() + RETRY_BUDGET;
    let mut delay = RETRY_MIN_DELAY;
    let mut last_error: Option<String> = None;
    loop {
        if tokio::time::Instant::now() >= deadline {
            if let Some(error) = &last_error {
                tracing::warn!(class = "notification", source = "organization signal", error = %error, "organization signal not published");
            }
            return;
        }
        match organization_attempt(pool, organization_id, also).await {
            Ok(()) => return,
            Err(error) => {
                let now = tokio::time::Instant::now();
                if !is_connection_error(&error) || now >= deadline {
                    tracing::warn!(class = "notification", source = "organization signal", error = %error, "organization signal not published");
                    return;
                }
                last_error = Some(error.to_string());
                tokio::time::sleep(delay.min(deadline - now)).await;
                delay = (delay * 2).min(RETRY_MAX_DELAY);
            }
        }
    }
}

async fn organization_attempt(
    pool: &PgPool,
    organization_id: &str,
    also: &[&str],
) -> Result<(), sqlx::Error> {
    let user_ids = read_member_ids(pool, organization_id, also).await?;
    let envelopes: Vec<String> = user_ids
        .iter()
        .map(|user_id| {
            serde_json::json!({
                "topic": format!("organization-changes:{user_id}"),
                "payload": "",
            })
            .to_string()
        })
        .collect();
    publish_all(pool, &envelopes).await
}

async fn read_member_ids(
    pool: &PgPool,
    organization_id: &str,
    also: &[&str],
) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = crate::system_tx::begin(
        pool,
        "signal an organization's members",
        crate::system_tx::Isolation::ReadCommitted,
    )
    .await?;
    let members: Vec<String> = sqlx::query_scalar::<_, String>(
        "SELECT \"userId\" FROM member WHERE \"organizationId\" = $1 AND role <> $2",
    )
    .bind(organization_id)
    .bind(GUEST_ROLE)
    .fetch_all(&mut *tx)
    .await?;
    drop(tx);
    Ok(dedup_ids(members, also))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roster_topics_spaces_first_then_users_no_dedup() {
        let topics = roster_topics(&["s1", "s2"], &["u1"]);
        assert_eq!(
            topics,
            [
                ("roster-space:s1".to_owned(), String::new()),
                ("roster-space:s2".to_owned(), String::new()),
                ("roster-user:u1".to_owned(), String::new()),
            ]
        );
        let dupes = roster_topics(&["s1", "s1"], &[]);
        assert_eq!(dupes.len(), 2);
    }

    #[test]
    fn retryable_codes() {
        for code in ["57P01", "08006", "53300", "25006"] {
            assert!(is_retryable_code(Some(code)), "{code}");
        }
        for code in ["23505", "40001", "42P01"] {
            assert!(!is_retryable_code(Some(code)), "{code}");
        }
        assert!(!is_retryable_code(None));
        assert!(is_connection_error(&sqlx::Error::PoolTimedOut));
        assert!(!is_connection_error(&sqlx::Error::PoolClosed));
    }

    #[test]
    fn dedup_keeps_member_order_then_also() {
        let ids = dedup_ids(
            vec!["b".to_owned(), "a".to_owned()],
            &["a", "c", "b", "guest-also"],
        );
        assert_eq!(ids, ["b", "a", "c", "guest-also"]);
    }
}
