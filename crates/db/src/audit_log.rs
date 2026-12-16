//! Audit log reading, pruning and forwarding state (ACC-2).
//! TS source: packages/db/src/account/audit-events.ts (reading half),
//! packages/db/src/history/retention-days.ts,
//! packages/adapters/src/webhooks/audit-forwarding.ts (state rows).
//!
//! Every read runs in the caller's system-context transaction and
//! names the organization itself; row security never narrows these
//! queries accidentally.

use chrono::NaiveDateTime;
use serde_json::Value;
use sqlx::{FromRow, PgConnection};

use rakazo_contracts::account::{AuditActorType, AuditEvent, AuditEventPage, AuditOutcome};

use crate::error::Result;

const GUEST_ROLE: &str = "guest";
/// TS `BATCH_SIZE` for pruning slices and forwarding pages of the
/// export stream share the 500 page; pruning deletes 5,000-row
/// slices so one statement never holds a large table for minutes.
pub const PRUNE_SLICE: i64 = 5_000;
pub const MAX_RETENTION_DAYS: i64 = 36_500;

/// Who may read one organization's log (Q2, Q3): the organization of
/// the actor's space, and `Some(user)` when only that person's own
/// events are visible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditAccess {
    pub organization_id: String,
    pub only_actor: Option<String>,
}

/// The equality and date filters of Q4 (`from` inclusive, `to`
/// exclusive), already validated and converted to UTC.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditFilter {
    pub from: Option<NaiveDateTime>,
    pub to: Option<NaiveDateTime>,
    pub space_id: Option<String>,
    pub actor_id: Option<String>,
    pub action: Option<String>,
}

impl AuditFilter {
    /// Apply the reader's own limit over whatever they asked for
    /// (Q3): a limited reader's `actorId` is replaced, not refused.
    pub fn scoped(&self, access: &AuditAccess) -> AuditFilter {
        let mut scoped = self.clone();
        if let Some(actor) = &access.only_actor {
            scoped.actor_id = Some(actor.clone());
        }
        scoped
    }

    fn matches_no_event(&self, cursor: Option<&str>) -> bool {
        [
            self.space_id.as_deref(),
            self.actor_id.as_deref(),
            self.action.as_deref(),
            cursor,
        ]
        .into_iter()
        .flatten()
        .any(|value| value.contains('\0'))
    }
}

/// One stored audit row, before the DTO shaping of Q8/Q9.
#[derive(Clone, Debug, FromRow)]
pub struct AuditRow {
    pub id: String,
    #[sqlx(rename = "createdAt")]
    pub created_at: NaiveDateTime,
    #[sqlx(rename = "organizationId")]
    pub organization_id: String,
    #[sqlx(rename = "spaceId")]
    pub space_id: Option<String>,
    #[sqlx(rename = "spaceName")]
    pub space_name: Option<String>,
    #[sqlx(rename = "actorType")]
    pub actor_type: String,
    #[sqlx(rename = "actorId")]
    pub actor_id: Option<String>,
    #[sqlx(rename = "actorLabel")]
    pub actor_label: Option<String>,
    pub action: String,
    #[sqlx(rename = "targetType")]
    pub target_type: Option<String>,
    #[sqlx(rename = "targetId")]
    pub target_id: Option<String>,
    #[sqlx(rename = "targetLabel")]
    pub target_label: Option<String>,
    pub outcome: String,
    #[sqlx(rename = "runId")]
    pub run_id: Option<String>,
    #[sqlx(rename = "threadId")]
    pub thread_id: Option<String>,
    pub ip: Option<String>,
    #[sqlx(rename = "userAgent")]
    pub user_agent: Option<String>,
    pub metadata: Value,
}

const ROW_COLUMNS: &str = r#"id, "createdAt", "organizationId", "spaceId", "spaceName",
    "actorType", "actorId", "actorLabel", action, "targetType", "targetId",
    "targetLabel", outcome, "runId", "threadId", ip, "userAgent", metadata"#;

/// TS `organizationRole`: owner when any comma-separated part is the
/// owner role, admin when any part trims to `admin`, else member.
fn everyone_reads(role: &str) -> bool {
    role.split(',')
        .any(|part| part.trim().eq_ignore_ascii_case("owner"))
        || role.split(',').any(|part| part.trim() == "admin")
}

/// The organization whose log this actor may read (Q2, Q3): a
/// non-guest member of the organization that owns the actor's space.
/// Owners and admins read everyone's events; another full member
/// reads only their own.
pub async fn access(
    conn: &mut PgConnection,
    user_id: &str,
    space_id: &str,
) -> Result<Option<AuditAccess>> {
    let row: Option<(String, String)> = sqlx::query_as(
        r#"SELECT m."organizationId", m.role FROM member m
           JOIN spaces s ON s."organizationId" = m."organizationId"
           WHERE m."userId" = $1 AND s.id = $2 AND m.role <> $3
           LIMIT 1"#,
    )
    .bind(user_id)
    .bind(space_id)
    .bind(GUEST_ROLE)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|(organization_id, role)| AuditAccess {
        organization_id: organization_id.clone(),
        only_actor: (!everyone_reads(&role)).then(|| user_id.to_owned()),
    }))
}

/// One page, newest first (Q6, Q7). `limit` is the caller's page
/// size (1 to 500, validated before); one more row is read to know
/// whether a next cursor exists.
pub async fn list(
    conn: &mut PgConnection,
    organization_id: &str,
    filter: &AuditFilter,
    cursor: Option<&str>,
    limit: i64,
) -> Result<AuditEventPage> {
    if filter.matches_no_event(cursor) {
        return Ok(AuditEventPage {
            events: Vec::new(),
            next_cursor: None,
        });
    }
    let after: Option<NaiveDateTime> = match cursor {
        Some(id) => {
            let found: Option<NaiveDateTime> = sqlx::query_scalar(
                r#"SELECT "createdAt" FROM audit_events
                   WHERE id = $1 AND "organizationId" = $2"#,
            )
            .bind(id)
            .bind(organization_id)
            .fetch_optional(&mut *conn)
            .await?;
            match found {
                Some(created_at) => Some(created_at),
                None => {
                    return Ok(AuditEventPage {
                        events: Vec::new(),
                        next_cursor: None,
                    });
                }
            }
        }
        None => None,
    };
    let sql = format!(
        r#"SELECT {ROW_COLUMNS} FROM audit_events
           WHERE "organizationId" = $1
             AND ($2::text IS NULL OR "spaceId" = $2)
             AND ($3::text IS NULL OR "actorId" = $3)
             AND ($4::text IS NULL OR action = $4)
             AND ($5::timestamp IS NULL OR "createdAt" >= $5)
             AND ($6::timestamp IS NULL OR "createdAt" < $6)
             AND ($7::timestamp IS NULL OR "createdAt" < $7
                  OR ("createdAt" = $7 AND id < $8))
           ORDER BY "createdAt" DESC, id DESC
           LIMIT $9"#
    );
    let rows: Vec<AuditRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(organization_id)
        .bind(&filter.space_id)
        .bind(&filter.actor_id)
        .bind(&filter.action)
        .bind(filter.from)
        .bind(filter.to)
        .bind(after)
        .bind(cursor)
        .bind(limit + 1)
        .fetch_all(&mut *conn)
        .await?;
    let has_more = (rows.len() as i64) > limit;
    let events: Vec<AuditEvent> = rows
        .into_iter()
        .take(limit.max(0) as usize)
        .map(dto)
        .collect();
    let next_cursor = if has_more {
        events.last().map(|event| event.id.clone())
    } else {
        None
    };
    Ok(AuditEventPage {
        events,
        next_cursor,
    })
}

/// The wire shape of one stored row (Q8, Q9): unknown actor types
/// answer as `system`, unknown outcomes as `success`; metadata
/// keeps only string, number, boolean and null values, with one
/// warning per row that dropped any.
pub fn dto(row: AuditRow) -> AuditEvent {
    let actor_type = match row.actor_type.as_str() {
        "user" => AuditActorType::User,
        "bot" => AuditActorType::Bot,
        _ => AuditActorType::System,
    };
    let outcome = match row.outcome.as_str() {
        "failure" => AuditOutcome::Failure,
        "denied" => AuditOutcome::Denied,
        _ => AuditOutcome::Success,
    };
    AuditEvent {
        created_at: row.created_at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        actor_type,
        outcome,
        metadata: stored_metadata(&row),
        id: row.id,
        organization_id: row.organization_id,
        space_id: row.space_id,
        space_name: row.space_name,
        actor_id: row.actor_id,
        actor_label: row.actor_label,
        action: row.action,
        target_type: row.target_type,
        target_id: row.target_id,
        target_label: row.target_label,
        run_id: row.run_id,
        thread_id: row.thread_id,
        ip: row.ip,
        user_agent: row.user_agent,
    }
}

fn stored_metadata(row: &AuditRow) -> rakazo_contracts::account::AuditEventMetadata {
    let mut kept = rakazo_contracts::account::AuditEventMetadata::new();
    let mut dropped = 0usize;
    if let Value::Object(map) = &row.metadata {
        for (key, value) in map {
            let scalar = match value {
                Value::Null | Value::Bool(_) | Value::String(_) => true,
                Value::Number(number) => number.as_f64().is_none_or(|number| number.is_finite()),
                Value::Array(_) | Value::Object(_) => false,
            };
            if scalar {
                kept.insert(key.clone(), value.clone());
            } else {
                dropped += 1;
            }
        }
    }
    if dropped > 0 {
        tracing::warn!(
            event_id = %row.id,
            dropped,
            "Stored audit metadata holds values in another shape; reading the rest"
        );
    }
    kept
}

/// Which retention table a prune slice deletes from (P2).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RetentionTable {
    AuditEvents,
    SecurityEvents,
}

impl RetentionTable {
    fn name(self) -> &'static str {
        match self {
            RetentionTable::AuditEvents => "audit_events",
            RetentionTable::SecurityEvents => "security_events",
        }
    }
}

/// Delete rows older than the cutoff in slices of [`PRUNE_SLICE`]
/// until a slice comes back short; returns the rows removed (P2).
pub async fn prune(
    conn: &mut PgConnection,
    table: RetentionTable,
    cutoff: NaiveDateTime,
) -> Result<u64> {
    let name = table.name();
    let mut removed: u64 = 0;
    loop {
        let sql = format!(
            r#"DELETE FROM {name} WHERE id IN
                 (SELECT id FROM {name} WHERE "createdAt" < $1 LIMIT $2)"#
        );
        let result = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(cutoff)
            .bind(PRUNE_SLICE)
            .execute(&mut *conn)
            .await?;
        let count = result.rows_affected();
        removed += count;
        if count < PRUNE_SLICE as u64 {
            return Ok(removed);
        }
    }
}

/// A retention setting (P1): blank is the fallback; anything else
/// must be digits only, 1 to [`MAX_RETENTION_DAYS`].
pub fn parse_retention_days(
    name: &'static str,
    raw: Option<&str>,
    fallback: i64,
) -> std::result::Result<i64, String> {
    let text = raw.map(str::trim).unwrap_or("");
    if text.is_empty() {
        return Ok(fallback);
    }
    let invalid =
        || format!("{name} must be a whole number of days from 1 to {MAX_RETENTION_DAYS}");
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    let days: i64 = text.parse().map_err(|_| invalid())?;
    if !(1..=MAX_RETENTION_DAYS).contains(&days) {
        return Err(invalid());
    }
    Ok(days)
}

/// The forwarding cursor and backoff state (F2-F4), one row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForwardingState {
    pub last_created_at: Option<NaiveDateTime>,
    pub last_event_id: Option<String>,
    pub failures: i32,
    pub next_attempt_at: Option<NaiveDateTime>,
}

/// Create the forwarding row when absent (TS upsert), then read it.
pub async fn forwarding_state(conn: &mut PgConnection) -> Result<ForwardingState> {
    sqlx::query(
        r#"INSERT INTO audit_event_forwarding (id, "updatedAt") VALUES ('default', now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .execute(&mut *conn)
    .await?;
    #[derive(FromRow)]
    struct StateRow {
        #[sqlx(rename = "lastCreatedAt")]
        last_created_at: Option<NaiveDateTime>,
        #[sqlx(rename = "lastEventId")]
        last_event_id: Option<String>,
        failures: i32,
        #[sqlx(rename = "nextAttemptAt")]
        next_attempt_at: Option<NaiveDateTime>,
    }
    let row: Option<StateRow> = sqlx::query_as(
        r#"SELECT "lastCreatedAt", "lastEventId", failures, "nextAttemptAt"
               FROM audit_event_forwarding WHERE id = 'default'"#,
    )
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match row {
        Some(row) => ForwardingState {
            last_created_at: row.last_created_at,
            last_event_id: row.last_event_id,
            failures: row.failures,
            next_attempt_at: row.next_attempt_at,
        },
        None => ForwardingState::default(),
    })
}

/// One forwarding batch (F2): oldest first, strictly after the
/// cursor when one is stored, only rows older than the settle bound.
pub async fn forwarding_batch(
    conn: &mut PgConnection,
    after: Option<(NaiveDateTime, &str)>,
    settled_before: NaiveDateTime,
    limit: i64,
) -> Result<Vec<AuditRow>> {
    let sql = format!(
        r#"SELECT {ROW_COLUMNS} FROM audit_events
           WHERE "createdAt" < $1
             AND ($2::timestamp IS NULL OR "createdAt" > $2
                  OR ("createdAt" = $2 AND id > $3))
           ORDER BY "createdAt" ASC, id ASC
           LIMIT $4"#
    );
    let (after_at, after_id) = match after {
        Some((created_at, id)) => (Some(created_at), Some(id)),
        None => (None, None),
    };
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(settled_before)
        .bind(after_at)
        .bind(after_id)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows)
}

/// Record an accepted batch (F3): cursor at its last row, failures
/// cleared, no next attempt scheduled.
pub async fn store_forwarding_success(
    conn: &mut PgConnection,
    last_created_at: NaiveDateTime,
    last_event_id: &str,
) -> Result<()> {
    sqlx::query(
        r#"UPDATE audit_event_forwarding
           SET "lastCreatedAt" = $1, "lastEventId" = $2, failures = 0,
               "nextAttemptAt" = NULL, "updatedAt" = now()
           WHERE id = 'default'"#,
    )
    .bind(last_created_at)
    .bind(last_event_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Record a failed batch (F4): the cursor stays, the failure count
/// and its next attempt move.
pub async fn store_forwarding_failure(
    conn: &mut PgConnection,
    failures: i32,
    next_attempt_at: NaiveDateTime,
) -> Result<()> {
    sqlx::query(
        r#"UPDATE audit_event_forwarding
           SET failures = $1, "nextAttemptAt" = $2, "updatedAt" = now()
           WHERE id = 'default'"#,
    )
    .bind(failures)
    .bind(next_attempt_at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_parsing_matches_ts() {
        assert_eq!(parse_retention_days("X", None, 90), Ok(90));
        assert_eq!(parse_retention_days("X", Some("  "), 90), Ok(90));
        assert_eq!(parse_retention_days("X", Some(" 42 "), 90), Ok(42));
        assert_eq!(parse_retention_days("X", Some("36500"), 90), Ok(36500));
        for bad in ["0", "36501", "-1", "1.5", "abc", "99999999999999999999999"] {
            let err = parse_retention_days("X", Some(bad), 90).unwrap_err();
            assert_eq!(err, "X must be a whole number of days from 1 to 36500");
        }
    }

    #[test]
    fn reader_roles_match_ts() {
        assert!(everyone_reads("owner"));
        assert!(everyone_reads("admin"));
        assert!(everyone_reads("member, admin"));
        assert!(everyone_reads("owner,member"));
        assert!(!everyone_reads("member"));
        assert!(!everyone_reads("guest"));
        assert!(!everyone_reads(""));
    }
}
