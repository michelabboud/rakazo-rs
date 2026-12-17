//! Taking one person out of one space (ORG-6): the
//! departure transaction every removal, leave,
//! organization removal and account departure runs.
//! TS source: `departSpace` in
//! `packages/db/src/spaces/space-members.ts`, with
//! `handOwnership` (handover.rs), `rehomeSharedItems`
//! (rehome.rs) and `createPendingSteeringRun`
//! (steering.rs).
//!
//! The TS options map to kinds as follows:
//!
//! | TS options | kind |
//! |---|---|
//! | `removedBy` | `Removed { by }` |
//! | `leaving` | `Left` |
//! | `handOver` + `fallbackOwnerId` | `OrganizationRemoval { by }` |
//! | `handOver` (account deleted) | `AccountDeleted` |
//! | `leaving` + `deactivated` | `Deactivated` |
//!
//! One SERIALIZABLE transaction with three attempts in
//! `system_tx`; nothing outside the database happens
//! until it commits. Lock order: the space lock, then
//! the user row (deactivation), then membership rows,
//! then the cancellation machinery's own order.

pub mod handover;
pub mod rehome;
pub mod steering;

use std::collections::HashSet;

use sqlx::{PgConnection, PgPool, Row};

use crate::lifecycle_mail::is_owner_role;
use crate::queue::Job;
use crate::run_cancellation::append_cancellation_event;
use crate::run_teardown::{RunRef, StoppedWork, cancel_runs};
use crate::spaces;
use crate::system_tx::{Isolation, begin, is_conflict};

/// Who leaves, and under which checks (see the table in
/// the module comment).
#[derive(Clone, Copy, Debug)]
pub enum DepartureKind<'a> {
    /// `spaces/members/remove`: an owner removes them.
    Removed { by: &'a str },
    /// `spaces/members/leave`.
    Left,
    /// One space of an organization removal: hand-over
    /// to the longest-standing full member, else the
    /// remover (`by`).
    OrganizationRemoval { by: &'a str },
    /// Account deletion leaving invited spaces.
    AccountDeleted,
    /// Account deactivation leaving invited spaces.
    Deactivated,
}

impl DepartureKind<'_> {
    fn leaving(&self) -> bool {
        matches!(self, DepartureKind::Left | DepartureKind::Deactivated)
    }
    fn hand_over(&self) -> bool {
        matches!(
            self,
            DepartureKind::OrganizationRemoval { .. } | DepartureKind::AccountDeleted
        )
    }
    fn fallback_owner(&self) -> Option<&str> {
        match self {
            DepartureKind::OrganizationRemoval { by } => Some(by),
            _ => None,
        }
    }
    fn deactivated(&self) -> bool {
        matches!(self, DepartureKind::Deactivated)
    }
}

/// One departing person in one space (plan step 1).
pub struct Departing<'a> {
    pub space_id: &'a str,
    pub user_id: &'a str,
    pub kind: DepartureKind<'a>,
}

/// One screen the departing person held, its lease
/// already ended in the transaction (P9).
#[derive(Clone, Debug)]
pub struct HeldControl {
    pub computer_id: String,
    pub lease_id: String,
}

/// One retired member computer (P10), to delete after
/// the commit; its backup cleanup job is recorded in
/// the same transaction.
#[derive(Clone, Debug)]
pub struct RetiredComputer {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
}

/// What a committed departure stopped (E1's input).
#[derive(Clone, Debug, Default)]
pub struct Departure {
    pub cancelled_run_ids: Vec<String>,
    /// Runs queued for other members' follow-ups that
    /// waited behind a cancelled run.
    pub continuation_run_ids: Vec<String>,
    /// Computer uses of the cancelled runs, for the
    /// supervisor teardown.
    pub computers: Vec<crate::run_teardown::ComputerUse>,
    pub held_controls: Vec<HeldControl>,
    /// (thread, run, newest cancelled seq) per thread.
    pub events: Vec<(String, String, i32)>,
    pub member_computers: Vec<RetiredComputer>,
}

impl Departure {
    /// The cancelled work as `run_stop` consumes it.
    pub fn stopped_work(&self) -> StoppedWork {
        StoppedWork {
            run_ids: self.cancelled_run_ids.clone(),
            computers: self.computers.clone(),
        }
    }
}

/// The departure refusals (SM's `ClientError` classes,
/// plus the org manager refusal of P4).
#[derive(Debug)]
pub enum DepartureError {
    /// "Member not found" (404): no membership row, or
    /// (organization removal) no longer a guest.
    MemberNotFound,
    /// "Only the space owner can do that" (403).
    OwnerRequired,
    /// "The space owner cannot be removed" (400).
    CannotRemoveOwner,
    /// "The space owner cannot leave; delete the space
    /// instead" (400).
    CannotLeaveOwner,
    /// P4's fallback owner no longer manages the
    /// organization (ORG-2's refusal).
    AdminRequired,
    /// A deactivation saw a reactivated account; the
    /// caller stops quietly.
    Reactivated,
    Database(sqlx::Error),
}

impl std::fmt::Display for DepartureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DepartureError::MemberNotFound => write!(f, "Member not found"),
            DepartureError::OwnerRequired => write!(f, "Only the space owner can do that"),
            DepartureError::CannotRemoveOwner => {
                write!(f, "The space owner cannot be removed")
            }
            DepartureError::CannotLeaveOwner => {
                write!(f, "The space owner cannot leave; delete the space instead")
            }
            DepartureError::AdminRequired => write!(f, "organization admin required"),
            DepartureError::Reactivated => write!(f, "account reactivated"),
            DepartureError::Database(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DepartureError {}

impl From<sqlx::Error> for DepartureError {
    fn from(error: sqlx::Error) -> Self {
        DepartureError::Database(error)
    }
}

type DepartureResult<T> = Result<T, DepartureError>;

/// Take one person out of one space (P1-P15), with up
/// to three serializable attempts.
pub async fn depart(pool: &PgPool, departing: &Departing<'_>) -> DepartureResult<Departure> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut tx = begin(
            pool,
            "take a departing member's space content to its owner",
            Isolation::Serializable,
        )
        .await?;
        match depart_once(&mut tx, departing).await {
            Ok(departure) => {
                tx.commit().await?;
                return Ok(departure);
            }
            Err(DepartureError::Database(error)) if is_conflict(&error) && attempt < 3 => {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn depart_once(
    tx: &mut PgConnection,
    departing: &Departing<'_>,
) -> DepartureResult<Departure> {
    let space_id = departing.space_id;
    let user_id = departing.user_id;
    let kind = departing.kind;
    spaces::lock_space(tx, space_id)
        .await
        .map_err(|error| match error {
            spaces::SpaceError::Database(inner) => DepartureError::Database(inner),
            other => DepartureError::Database(sqlx::Error::Configuration(
                Box::new(std::io::Error::other(other.to_string())),
            )),
        })?;
    if kind.deactivated() {
        let active: Option<Option<chrono::NaiveDateTime>> = sqlx::query_scalar(
            r#"SELECT "deactivatedAt" FROM "user" WHERE id = $1 FOR SHARE"#,
        )
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
        match active {
            Some(Some(_)) => {}
            _ => return Err(DepartureError::Reactivated),
        }
    }
    let departing_row = sqlx::query(
        r#"SELECT sm.id, sm."organizationId", sm.role, m.role AS member_role
             FROM space_members sm
             JOIN member m ON m."organizationId" = sm."organizationId"
                          AND m."userId" = sm."userId"
            WHERE sm."spaceId" = $1 AND sm."userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(departing_row) = departing_row else {
        return Err(DepartureError::MemberNotFound);
    };
    let departing_id: String = departing_row.try_get("id")?;
    let organization_id: String = departing_row.try_get("organizationId")?;
    let departing_role: String = departing_row.try_get("role")?;
    let departing_member_role: String = departing_row.try_get("member_role")?;
    // An organization removal stops for someone who has
    // joined the organization again meanwhile (P1).
    if kind.fallback_owner().is_some() && departing_member_role != "guest" {
        return Err(DepartureError::MemberNotFound);
    }
    let other_rows = sqlx::query(
        r#"SELECT sm."userId" AS user_id, sm.role AS role, m.role AS member_role
             FROM space_members sm
             JOIN member m ON m."organizationId" = sm."organizationId"
                          AND m."userId" = sm."userId"
            WHERE sm."spaceId" = $1 AND sm."userId" <> $2
            ORDER BY sm."createdAt" ASC, sm.id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut others: Vec<handover::OtherMember> = Vec::with_capacity(other_rows.len());
    for row in &other_rows {
        others.push(handover::OtherMember {
            user_id: row.try_get("user_id")?,
            role: row.try_get("role")?,
            member_role: row.try_get("member_role")?,
        });
    }
    // P2: a removal rechecks the remover under the lock.
    if let DepartureKind::Removed { by } = kind {
        let remover = others.iter().find(|member| member.user_id == by);
        if !remover.is_some_and(|member| is_owner_role(&member.role)) {
            return Err(DepartureError::OwnerRequired);
        }
        if is_owner_role(&departing_role) {
            return Err(DepartureError::CannotRemoveOwner);
        }
    }
    if kind.leaving() && is_owner_role(&departing_role) {
        return Err(DepartureError::CannotLeaveOwner);
    }
    let owner_id = handover::pick_new_owner(
        tx,
        &others,
        &handover::OwnerPick {
            space_id,
            departing_user_id: user_id,
            departing_role: &departing_role,
            organization_id: &organization_id,
            hand_over: kind.hand_over(),
            fallback_owner_id: kind.fallback_owner(),
        },
    )
    .await?;
    let Some(owner_id) = owner_id else {
        return Err(if kind.hand_over() {
            DepartureError::CannotLeaveOwner
        } else {
            DepartureError::CannotRemoveOwner
        });
    };

    // P6: their active runs end, progress events go,
    // one run.cancelled per run, their steering goes,
    // and other people's waiting follow-ups start.
    let run_rows = sqlx::query(
        r#"SELECT id, "botId", "threadId", "spaceId" FROM runs
            WHERE "spaceId" = $1 AND "userId" = $2 AND status = ANY($3)
            ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(ACTIVE_RUN_STATUSES)
    .fetch_all(&mut *tx)
    .await?;
    let mut runs: Vec<RunRef> = Vec::with_capacity(run_rows.len());
    for row in &run_rows {
        runs.push(RunRef {
            id: row.try_get("id")?,
            bot_id: row.try_get("botId")?,
            thread_id: row.try_get("threadId")?,
            space_id: row.try_get("spaceId")?,
        });
    }
    let cancelled_run_ids: Vec<String> = runs.iter().map(|run| run.id.clone()).collect();
    let stopped = cancel_runs(tx, &runs, None).await?;
    let cancelled: HashSet<&str> = stopped.run_ids.iter().map(String::as_str).collect();
    if !cancelled.is_empty() {
        sqlx::query(
            r#"DELETE FROM events WHERE type = 'thread.progress' AND "runId" = ANY($1)"#,
        )
        .bind(&cancelled_run_ids)
        .execute(&mut *tx)
        .await?;
    }
    let mut latest_seq: Vec<(String, String, i32)> = Vec::new();
    let mut seq_by_thread: std::collections::HashMap<String, (String, i32)> =
        std::collections::HashMap::new();
    for run in &runs {
        if !cancelled.contains(run.id.as_str()) {
            continue;
        }
        let seq = append_cancellation_event(
            tx,
            &run.thread_id,
            &run.bot_id,
            &run.id,
            serde_json::json!({}),
        )
        .await?;
        seq_by_thread.insert(run.thread_id.clone(), (run.id.clone(), seq));
    }
    for (thread_id, (run_id, seq)) in seq_by_thread {
        latest_seq.push((thread_id, run_id, seq));
    }
    sqlx::query(
        r#"DELETE FROM steering_messages s
            WHERE s."userId" = $1 AND EXISTS (
              SELECT 1 FROM bots b WHERE b.id = s."botId" AND b."spaceId" = $2)"#,
    )
    .bind(user_id)
    .bind(space_id)
    .execute(&mut *tx)
    .await?;
    let mut continuation_run_ids: Vec<String> = Vec::new();
    let mut waiting: Vec<(String, String)> = Vec::new();
    for run in &runs {
        if cancelled.contains(run.id.as_str()) {
            let pair = (run.thread_id.clone(), run.bot_id.clone());
            if !waiting.contains(&pair) {
                waiting.push(pair);
            }
        }
    }
    for (thread_id, bot_id) in &waiting {
        if let Some(run_id) =
            steering::create_pending_steering_run(tx, space_id, thread_id, bot_id).await?
        {
            continuation_run_ids.push(run_id);
        }
    }

    move_sections(tx, space_id, user_id, &owner_id).await?;
    // P8: bots, non-private threads, groups change hands.
    sqlx::query(r#"UPDATE bots SET "userId" = $3 WHERE "spaceId" = $1 AND "userId" = $2"#)
        .bind(space_id)
        .bind(user_id)
        .bind(&owner_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"UPDATE threads SET "userId" = $3
            WHERE "spaceId" = $1 AND "userId" = $2 AND "memberUserId" IS NULL"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(&owner_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE chat_groups SET "userId" = $3 WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(&owner_id)
    .execute(&mut *tx)
    .await?;

    // P9: held screens end their lease before the
    // computers change hands.
    let held_rows = sqlx::query(
        r#"SELECT id, "controlLeaseId" FROM computers
            WHERE "spaceId" = $1 AND "controlHolder" = 'user'
              AND ("controlUserId" = $2 OR ("controlUserId" IS NULL AND "userId" = $2))"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut held_controls: Vec<HeldControl> = Vec::new();
    let mut held_ids: Vec<String> = Vec::new();
    for row in &held_rows {
        let computer_id: String = row.try_get("id")?;
        held_ids.push(computer_id.clone());
        if let Some(lease_id) = row.try_get::<Option<String>, _>("controlLeaseId")? {
            held_controls.push(HeldControl {
                computer_id,
                lease_id,
            });
        }
    }
    if !held_ids.is_empty() {
        sqlx::query(
            r#"UPDATE computers
                SET "controlLeaseExpiresAt" = now(), "controlUserId" = $2
              WHERE id = ANY($1)"#,
        )
        .bind(&held_ids)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }

    // P10: their member computers retire; the rest
    // change hands; the team computer key follows.
    let member_computers = retire_member_computers(tx, space_id, user_id).await?;
    sqlx::query(
        r#"UPDATE computers SET "userId" = $3
            WHERE "spaceId" = $1 AND "userId" = $2 AND scope <> 'member'"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(&owner_id)
    .execute(&mut *tx)
    .await?;
    let team_key = format!("team:{space_id}:{user_id}");
    let team_row: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM computers WHERE "scopeKey" = $1"#,
    )
    .bind(&team_key)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(team_id) = team_row {
        let owner_key = format!("team:{space_id}:{owner_id}");
        let owner_has_team: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM computers WHERE "scopeKey" = $1)"#,
        )
        .bind(&owner_key)
        .fetch_one(&mut *tx)
        .await?;
        let new_key = if is_owner_role(&departing_role) && !owner_has_team {
            owner_key
        } else {
            format!("transferred:{team_id}")
        };
        sqlx::query(r#"UPDATE computers SET "scopeKey" = $2 WHERE id = $1"#)
            .bind(&team_id)
            .bind(&new_key)
            .execute(&mut *tx)
            .await?;
    }

    // P11: routines stop; private-chat ones stay
    // theirs, the rest pass paused.
    sqlx::query(
        r#"UPDATE routines SET active = false, "nextRunAt" = NULL, "resumeOnRestore" = false
            WHERE "spaceId" = $1 AND "memberUserId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE routines
            SET "userId" = $3, active = false, "nextRunAt" = NULL,
                "watchState" = NULL, "accountFailures" = 0, "resumeOnRestore" = false
          WHERE "spaceId" = $1 AND "userId" = $2 AND "memberUserId" IS NULL"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(&owner_id)
    .execute(&mut *tx)
    .await?;

    // P12/P13: their credentials and tools in this
    // space go; shared items rehome first.
    delete_where(tx, space_id, user_id, "bot_secrets").await?;
    delete_where(tx, space_id, user_id, "vault_credentials").await?;
    sqlx::query(
        r#"DELETE FROM bot_mcp_servers
            WHERE "spaceId" = $1 AND ("userId" = $2 OR "serverId" IN (
              SELECT id FROM mcp_servers WHERE "userId" = $2))"#,
    )
    .bind(space_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    rehome::rehome_shared_items(tx, space_id, user_id).await?;
    for table in [
        "capability_installs",
        "mcp_servers",
        "agent_skills",
        "mcp_server_spaces",
        "capability_install_spaces",
        "agent_skill_spaces",
        "vault_credential_bots",
        "mcp_oauth_sessions",
        "model_oauth_sessions",
        "connections",
        "messaging_identities",
        "messaging_link_codes",
        "messaging_installations",
        "messaging_install_sessions",
        "action_auto_review_preferences",
        "notification_preferences",
        "secrets",
    ] {
        delete_where(tx, space_id, user_id, table).await?;
    }
    sqlx::query(
        r#"DELETE FROM action_approval_rules
            WHERE "spaceId" = $1 AND "createdByUserId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"DELETE FROM space_invites
            WHERE "spaceId" = $1 AND "createdByUserId" = $2 AND "acceptedAt" IS NULL"#,
    )
    .bind(space_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;

    // P14/P15: the membership goes (the database takes
    // its cascades), then a guest's organization row
    // when no space there is left to them.
    sqlx::query(r#"DELETE FROM space_members WHERE id = $1"#)
        .bind(&departing_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"DELETE FROM member
            WHERE "organizationId" = $1 AND "userId" = $2 AND role = 'guest'
              AND NOT EXISTS (SELECT 1 FROM space_members sm
                               WHERE sm."organizationId" = $1 AND sm."userId" = $2)"#,
    )
    .bind(&organization_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;

    Ok(Departure {
        cancelled_run_ids: stopped.run_ids,
        continuation_run_ids,
        computers: stopped.computers,
        held_controls,
        events: latest_seq,
        member_computers,
    })
}

const ACTIVE_RUN_STATUSES: &[&str] = &[
    "queued",
    "leased",
    "running",
    "waiting_input",
    "waiting_takeover",
];

/// P7: sections merge into the new owner's same-named
/// ones; the rest change hands after the owner's last.
async fn move_sections(
    tx: &mut PgConnection,
    space_id: &str,
    from_user_id: &str,
    to_user_id: &str,
) -> DepartureResult<()> {
    let moving = sqlx::query(
        r#"SELECT id, name FROM bot_sections
            WHERE "spaceId" = $1 AND "userId" = $2
            ORDER BY position ASC, "createdAt" ASC"#,
    )
    .bind(space_id)
    .bind(from_user_id)
    .fetch_all(&mut *tx)
    .await?;
    let kept = sqlx::query(
        r#"SELECT id, name, position FROM bot_sections
            WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(space_id)
    .bind(to_user_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut kept_by_name: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut position: i32 = -1;
    for row in &kept {
        kept_by_name.insert(row.try_get("name")?, row.try_get("id")?);
        position = position.max(row.try_get::<i32, _>("position")?);
    }
    for row in &moving {
        let section_id: String = row.try_get("id")?;
        let name: String = row.try_get("name")?;
        if let Some(target) = kept_by_name.get(&name) {
            sqlx::query(r#"UPDATE bots SET "sectionId" = $2 WHERE "sectionId" = $1"#)
                .bind(&section_id)
                .bind(target)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                r#"UPDATE chat_groups SET "sectionId" = $2 WHERE "sectionId" = $1"#,
            )
            .bind(&section_id)
            .bind(target)
            .execute(&mut *tx)
            .await?;
            sqlx::query(r#"DELETE FROM bot_sections WHERE id = $1"#)
                .bind(&section_id)
                .execute(&mut *tx)
                .await?;
        } else {
            position += 1;
            sqlx::query(
                r#"UPDATE bot_sections SET "userId" = $2, position = $3 WHERE id = $1"#,
            )
            .bind(&section_id)
            .bind(to_user_id)
            .bind(position)
            .execute(&mut *tx)
            .await?;
        }
    }
    Ok(())
}

/// P10 retire (ORG-22 D8): member computers leave
/// their bot's reach and record a backup cleanup job
/// in this transaction.
async fn retire_member_computers(
    tx: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> DepartureResult<Vec<RetiredComputer>> {
    let rows = sqlx::query(
        r#"SELECT id FROM computers
            WHERE "spaceId" = $1 AND "userId" = $2 AND scope = 'member'"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut retired: Vec<RetiredComputer> = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: String = row.try_get("id")?;
        sqlx::query(
            r#"UPDATE computers SET "scopeKey" = 'retired:' || id, "memberBotId" = NULL
                WHERE id = $1"#,
        )
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        let job = Job {
            name: "computer.member-cleanup".to_owned(),
            payload: serde_json::json!({
                "spaceId": space_id,
                "userId": user_id,
                "computerId": id,
            }),
            queue_name: None,
            available_at: Some(chrono::Utc::now() + chrono::Duration::minutes(10)),
            max_attempts: Some(20),
            replace_key: Some(format!("computer.member-cleanup:{id}")),
        };
        enqueue_cleanup_job(tx, &job).await?;
        retired.push(RetiredComputer {
            id,
            space_id: space_id.to_owned(),
            user_id: user_id.to_owned(),
        });
    }
    Ok(retired)
}

/// Record one backup cleanup job on the departure
/// connection, with the queue's own insert statement.
async fn enqueue_cleanup_job(tx: &mut PgConnection, job: &Job) -> DepartureResult<()> {
    sqlx::query(crate::queue::ENQUEUE_JOB_SQL)
        .bind(&job.name)
        .bind(&job.payload)
        .bind(&job.queue_name)
        .bind(job.available_at)
        .bind(job.max_attempts)
        .bind(&job.replace_key)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// P12's repeated shape: the person's rows of one
/// space-scoped table go. The table names are the
/// fixed list above, never caller input.
async fn delete_where(
    tx: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    table: &str,
) -> DepartureResult<()> {
    let sql = format!(
        r#"DELETE FROM {table} WHERE "spaceId" = $1 AND "userId" = $2"#
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(space_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

