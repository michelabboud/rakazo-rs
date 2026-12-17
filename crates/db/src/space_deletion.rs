//! Delete a space with everything in it (ORG-7): the
//! claim, the per-bot teardown rows, and the final
//! delete shared with organization and account
//! deletion (ORG-21, ACC-25). TS source:
//! `packages/db/src/spaces/spaces.ts`
//! (`assertSpaceDeletable`, `claimSpaceDeletionForMember`,
//! `claimSpaceForDeletion`, `deleteClaimedSpaceForMember`,
//! `deleteClaimedSpace`, `rehomeMemberItems`) and
//! `packages/db/src/billing/spending.ts`
//! (`releasePendingSpacePayments`).
//!
//! A claimed space holds no new content (creation takes
//! the space lock and rejects a claimed space), so once
//! claimed it only loses content. Destroys are
//! idempotent, so a stale claim may be taken over after
//! five minutes.

use std::time::Duration;

use chrono::NaiveDateTime;
use sqlx::{PgConnection, PgPool, Row};

use crate::leases::{HeldLease, LeaseError};
use crate::lifecycle_mail::is_owner_role;
use crate::row_cascade::{self, SpaceFiles};
use crate::spaces;
use crate::system_tx::{Isolation, begin, is_conflict};

mod destroy;
mod rehome;

pub use destroy::{DestroyedBot, destroy_bot};
pub use rehome::rehome_items_leaving;

/// How long a deletion claim outlives its last renewal
/// (TS `SPACE_DELETION_CLAIM_TIMEOUT_MS`); also the
/// space-deletion lease's TTL.
pub const CLAIM_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The refusals of the space deletion (D1, D3), in TS
/// `ClientError` terms; the RPC layer maps codes.
#[derive(Debug, thiserror::Error)]
pub enum SpaceDeletionError {
    /// No membership in the caller's current space:
    /// TS `IsolationError`, answered as a plain 404.
    #[error("Resource not found")]
    Isolation,
    #[error("Space not found")]
    NotFound,
    #[error("Only the space owner can delete it")]
    NotOwner,
    #[error("The default space cannot be deleted")]
    DefaultSpace,
    #[error("The last remaining space cannot be deleted")]
    LastSpace,
    #[error("Space deletion is already in progress")]
    InProgress,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub type SpaceDeletionResult<T> = Result<T, SpaceDeletionError>;

impl From<LeaseError> for SpaceDeletionError {
    fn from(error: LeaseError) -> Self {
        match error {
            LeaseError::Database(inner) => SpaceDeletionError::Database(inner),
            // Held or lost: the attempt is over, answered
            // as the deletion already being in progress.
            LeaseError::Held(_) | LeaseError::Lost(_) => SpaceDeletionError::InProgress,
        }
    }
}

/// Who deletes (D1): the caller, acting from
/// `current_space_id`, on `space_id`.
#[derive(Clone, Copy, Debug)]
pub struct MemberTarget<'a> {
    pub user_id: &'a str,
    pub current_space_id: &'a str,
    pub space_id: &'a str,
}

/// A claimed space (D4).
#[derive(Clone, Copy, Debug)]
pub struct Claimed<'a> {
    pub user_id: &'a str,
    pub current_space_id: &'a str,
    pub space_id: &'a str,
    pub claim_id: &'a str,
}

/// One of the caller's spaces in the organization,
/// oldest first (`assertSpaceDeletable`'s answer).
#[derive(Clone, Debug)]
pub struct MemberSpace {
    pub space_id: String,
    pub is_default: bool,
}

/// The claim a member deletion took (D4).
#[derive(Clone, Debug)]
pub struct Claim {
    pub id: String,
    /// An earlier attempt's claim was taken over.
    pub recovered: bool,
}

/// Every bot of a claimed space, archived and other
/// members' included, for per-bot teardown.
#[derive(Clone, Debug)]
pub struct ClaimedBot {
    pub id: String,
    pub user_id: String,
    pub space_id: String,
    pub name: String,
    pub archived_at: Option<NaiveDateTime>,
    pub computer_id: Option<String>,
    pub webhook_secret_id: Option<String>,
}

/// A sandbox still provisioned in a claimed space once
/// its bots are gone (team computers).
#[derive(Clone, Debug)]
pub struct ClaimedComputer {
    pub id: String,
    pub home_key: String,
    pub kind: String,
    pub provider_ref: String,
}

/// A bot's dedicated computer (TS destroyBot reads it
/// by scope key `bot:<id>`), for the strict sandbox
/// destroy before the bot's rows go.
#[derive(Clone, Debug)]
pub struct DedicatedComputer {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
    pub kind: String,
    pub provider_ref: Option<String>,
    pub home_key: String,
}

/// Who a claimed space is deleted for (D8): the shared
/// body's three callers.
#[derive(Clone, Copy, Debug)]
pub enum DeleteFor<'a> {
    Member {
        user_id: &'a str,
        current_space_id: &'a str,
    },
    Organization {
        organization_id: &'a str,
    },
    Account {
        user_id: &'a str,
    },
}

/// A claimed space deleted: where the caller lands
/// (member deletions only) and what to remove after
/// commit.
#[derive(Clone, Debug)]
pub struct DeletedSpace {
    pub active_space_id: Option<String>,
    pub files: SpaceFiles,
}

/// What `claim_in` took over from an earlier claim.
#[derive(Clone, Debug)]
pub struct TakenOver {
    pub claim_id: Option<String>,
    pub deleting_at: Option<NaiveDateTime>,
    pub attempt_id: Option<String>,
}

/// `claimSpaceForDeletion`'s answer.
#[derive(Clone, Debug)]
pub struct ClaimOutcome {
    pub claimed: bool,
    pub took_over: Option<TakenOver>,
}

/// D1, in order: the target is a space of the caller in
/// the organization of the actor's space (else 404);
/// the caller's role there is owner (else 403); not the
/// default space (else 400); the caller belongs to more
/// than one space of this organization (else 400).
/// Returns the organization id and the caller's spaces
/// there, oldest first.
pub async fn assert_deletable(
    conn: &mut PgConnection,
    target: &MemberTarget<'_>,
) -> SpaceDeletionResult<(String, Vec<MemberSpace>)> {
    let current_org: Option<String> = sqlx::query_scalar(
        r#"SELECT "organizationId" FROM space_members
            WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(target.current_space_id)
    .bind(target.user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(current_org) = current_org else {
        return Err(SpaceDeletionError::Isolation);
    };
    let target_row = sqlx::query(
        r#"SELECT sm."organizationId", sm.role, s."isDefault"
           FROM space_members sm
           JOIN spaces s ON s.id = sm."spaceId"
           WHERE sm."spaceId" = $1 AND sm."userId" = $2"#,
    )
    .bind(target.space_id)
    .bind(target.user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(target_row) = target_row else {
        return Err(SpaceDeletionError::NotFound);
    };
    let target_org: String = target_row.try_get("organizationId")?;
    if target_org != current_org {
        return Err(SpaceDeletionError::NotFound);
    }
    let role: String = target_row.try_get("role")?;
    if !is_owner_role(&role) {
        return Err(SpaceDeletionError::NotOwner);
    }
    let is_default: bool = target_row.try_get("isDefault")?;
    if is_default {
        return Err(SpaceDeletionError::DefaultSpace);
    }
    let rows = sqlx::query(
        r#"SELECT sm."spaceId", s."isDefault"
           FROM space_members sm
           JOIN spaces s ON s.id = sm."spaceId"
           WHERE sm."userId" = $1 AND sm."organizationId" = $2
           ORDER BY sm."createdAt" ASC, sm.id ASC"#,
    )
    .bind(target.user_id)
    .bind(&current_org)
    .fetch_all(&mut *conn)
    .await?;
    let mut memberships: Vec<MemberSpace> = Vec::with_capacity(rows.len());
    for row in &rows {
        memberships.push(MemberSpace {
            space_id: row.try_get("spaceId")?,
            is_default: row.try_get("isDefault")?,
        });
    }
    if memberships.len() <= 1 {
        return Err(SpaceDeletionError::LastSpace);
    }
    Ok((current_org, memberships))
}

/// D4: the space lock, D1 again, then the claim itself
/// where no claim stands or the standing one is stale.
/// No row updated: another attempt is working (D3).
fn new_uuid() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let tick = FALLBACK_COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        bytes = (nanos ^ tick)
            .to_le_bytes()
            .repeat(2)
            .try_into()
            .unwrap_or([0u8; 16]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8],
        bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

pub async fn claim(pool: &PgPool, target: &MemberTarget<'_>) -> SpaceDeletionResult<Claim> {
    let claim_id = new_uuid();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut tx = begin(
            pool,
            "claim a space for deletion",
            Isolation::Serializable,
        )
        .await?;
        match claim_once(&mut tx, target, &claim_id).await {
            Ok(claimed) => {
                tx.commit().await?;
                return Ok(claimed);
            }
            Err(SpaceDeletionError::Database(error)) if is_conflict(&error) && attempt < 3 => {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn claim_once(
    tx: &mut PgConnection,
    target: &MemberTarget<'_>,
    claim_id: &str,
) -> SpaceDeletionResult<Claim> {
    spaces::lock_space(tx, target.space_id)
        .await
        .map_err(|error| match error {
            spaces::SpaceError::Database(inner) => SpaceDeletionError::Database(inner),
            other => SpaceDeletionError::Database(sqlx::Error::Configuration(Box::new(
                std::io::Error::other(other.to_string()),
            ))),
        })?;
    assert_deletable(tx, target).await?;
    let lifecycle: Option<Option<NaiveDateTime>> = sqlx::query_scalar(
        r#"SELECT "deletingAt" FROM spaces WHERE id = $1"#,
    )
    .bind(target.space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let recovered = lifecycle.flatten().is_some();
    let claimed = sqlx::query(
        r#"UPDATE spaces
            SET "deletingAt" = clock_timestamp(), "deletionClaimId" = $2
            WHERE id = $1
              AND ("deletingAt" IS NULL
                   OR "deletingAt" < now() - ($3::float8 * interval '1 millisecond'))"#,
    )
    .bind(target.space_id)
    .bind(claim_id)
    .bind(CLAIM_TIMEOUT.as_millis() as f64)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        return Err(SpaceDeletionError::InProgress);
    }
    Ok(Claim {
        id: claim_id.to_owned(),
        recovered,
    })
}

/// Keep a claim fresh (D4's renewal hook): only this
/// claim, only while the caller is still the space's
/// owner. False when the claim is someone else's or the
/// space is gone.
pub async fn renew(pool: &PgPool, claimed: &Claimed<'_>) -> SpaceDeletionResult<bool> {
    let updated = sqlx::query(
        r#"UPDATE spaces
            SET "deletingAt" = clock_timestamp()
            WHERE id = $1 AND "deletionClaimId" = $2
              AND EXISTS (SELECT 1 FROM space_members sm
                           WHERE sm."spaceId" = spaces.id
                             AND sm."userId" = $3 AND sm.role = 'owner')"#,
    )
    .bind(claimed.space_id)
    .bind(claimed.claim_id)
    .bind(claimed.user_id)
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// Give a fresh claim back (D5): only this caller's
/// claim, only while still the owner.
pub async fn release(pool: &PgPool, claimed: &Claimed<'_>) -> SpaceDeletionResult<()> {
    sqlx::query(
        r#"UPDATE spaces
            SET "deletingAt" = NULL, "deletionClaimId" = NULL
            WHERE id = $1 AND "deletionClaimId" = $2
              AND EXISTS (SELECT 1 FROM space_members sm
                           WHERE sm."spaceId" = spaces.id
                             AND sm."userId" = $3 AND sm.role = 'owner')"#,
    )
    .bind(claimed.space_id)
    .bind(claimed.claim_id)
    .bind(claimed.user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The organization id and name of a space, read before
/// its deletion for the audit row (D12).
pub async fn space_org_name(
    pool: &PgPool,
    space_id: &str,
) -> SpaceDeletionResult<Option<(String, String)>> {
    let row = sqlx::query(r#"SELECT "organizationId", name FROM spaces WHERE id = $1"#)
        .bind(space_id)
        .fetch_optional(pool)
        .await?;
    match row {
        Some(row) => Ok(Some((row.try_get("organizationId")?, row.try_get("name")?))),
        None => Ok(None),
    }
}

/// Every bot of the claimed space, oldest first.
pub async fn claimed_bots(
    pool: &PgPool,
    claimed: &Claimed<'_>,
) -> SpaceDeletionResult<Vec<ClaimedBot>> {
    let rows = sqlx::query(
        r#"SELECT b.id, b."userId", b."spaceId", b.name, b."archivedAt",
                  b."computerId", b."webhookSecretId"
           FROM bots b
           JOIN spaces s ON s.id = b."spaceId" AND s."deletionClaimId" = $2
           WHERE b."spaceId" = $1
           ORDER BY b."createdAt" ASC, b.id ASC"#,
    )
    .bind(claimed.space_id)
    .bind(claimed.claim_id)
    .fetch_all(pool)
    .await?;
    let mut bots = Vec::with_capacity(rows.len());
    for row in &rows {
        bots.push(ClaimedBot {
            id: row.try_get("id")?,
            user_id: row.try_get("userId")?,
            space_id: row.try_get("spaceId")?,
            name: row.try_get("name")?,
            archived_at: row.try_get("archivedAt")?,
            computer_id: row.try_get("computerId")?,
            webhook_secret_id: row.try_get("webhookSecretId")?,
        });
    }
    Ok(bots)
}

/// Sandboxes still provisioned in the claimed space
/// once its bots are gone (team computers).
pub async fn claimed_computers(
    pool: &PgPool,
    claimed: &Claimed<'_>,
) -> SpaceDeletionResult<Vec<ClaimedComputer>> {
    let rows = sqlx::query(
        r#"SELECT c.id, c."homeKey", c.kind, c."providerRef"
           FROM computers c
           JOIN spaces s ON s.id = c."spaceId" AND s."deletionClaimId" = $2
           WHERE c."spaceId" = $1 AND c."providerRef" IS NOT NULL"#,
    )
    .bind(claimed.space_id)
    .bind(claimed.claim_id)
    .fetch_all(pool)
    .await?;
    let mut computers = Vec::with_capacity(rows.len());
    for row in &rows {
        computers.push(ClaimedComputer {
            id: row.try_get("id")?,
            home_key: row.try_get("homeKey")?,
            kind: row.try_get("kind")?,
            provider_ref: row.try_get("providerRef")?,
        });
    }
    Ok(computers)
}

/// A bot's dedicated computer, by its scope key
/// (`bot:<id>`), for the strict sandbox destroy.
pub async fn dedicated_computer(
    pool: &PgPool,
    bot_id: &str,
) -> SpaceDeletionResult<Option<DedicatedComputer>> {
    let row = sqlx::query(
        r#"SELECT id, "spaceId", "userId", kind, "providerRef", "homeKey"
           FROM computers
           WHERE scope = 'dedicated' AND "scopeKey" = $1"#,
    )
    .bind(format!("bot:{bot_id}"))
    .fetch_optional(pool)
    .await?;
    match row {
        Some(row) => Ok(Some(DedicatedComputer {
            id: row.try_get("id")?,
            space_id: row.try_get("spaceId")?,
            user_id: row.try_get("userId")?,
            kind: row.try_get("kind")?,
            provider_ref: row.try_get("providerRef")?,
            home_key: row.try_get("homeKey")?,
        })),
        None => Ok(None),
    }
}

/// Whether this bot's row is still there (the service's
/// takeover check after a failed teardown, D6).
pub async fn bot_exists(pool: &PgPool, bot_id: &str) -> SpaceDeletionResult<bool> {
    let exists: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM bots WHERE id = $1)"#,
    )
    .bind(bot_id)
    .fetch_one(pool)
    .await?;
    Ok(exists)
}

/// Count the space's members who are not the given
/// person and not guests (TS `otherNonGuests`).
async fn other_non_guests(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> SpaceDeletionResult<i64> {
    let count: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM space_members sm
           JOIN member m ON m."organizationId" = sm."organizationId"
                        AND m."userId" = sm."userId"
           WHERE sm."spaceId" = $1 AND sm."userId" <> $2 AND m.role <> 'guest'"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(count)
}

/// Claim a space for a whole-account or
/// whole-organization deletion (S:837-875), keeping a
/// claim it already holds. Not claimed when the space
/// is gone or, with `sole_member_id`, someone else who
/// is not a guest belongs to it. With `resume`, a claim
/// under this token is an earlier attempt's, kept even
/// when someone joined since, and taken over only once
/// that attempt handed it over or it went stale.
pub async fn claim_in(
    tx: &mut PgConnection,
    space_id: &str,
    claim_id: &str,
    sole_member_id: Option<&str>,
    resume: bool,
    attempt_id: Option<&str>,
) -> SpaceDeletionResult<ClaimOutcome> {
    spaces::lock_space(tx, space_id)
        .await
        .map_err(|error| match error {
            spaces::SpaceError::Database(inner) => SpaceDeletionError::Database(inner),
            other => SpaceDeletionError::Database(sqlx::Error::Configuration(Box::new(
                std::io::Error::other(other.to_string()),
            ))),
        })?;
    let row = sqlx::query(
        r#"SELECT "deletingAt", "deletionClaimId", "deletionAttemptId"
           FROM spaces WHERE id = $1"#,
    )
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(ClaimOutcome {
            claimed: false,
            took_over: None,
        });
    };
    let deleting_at: Option<NaiveDateTime> = row.try_get("deletingAt")?;
    let held_claim: Option<String> = row.try_get("deletionClaimId")?;
    let held_attempt: Option<String> = row.try_get("deletionAttemptId")?;
    let earlier = held_claim.as_deref() == Some(claim_id);
    if earlier && !resume {
        return Ok(ClaimOutcome {
            claimed: true,
            took_over: None,
        });
    }
    if let Some(sole) = sole_member_id
        && !earlier
        && other_non_guests(tx, space_id, sole).await? > 0
    {
        return Ok(ClaimOutcome {
            claimed: false,
            took_over: None,
        });
    }
    let stale_before = chrono::Utc::now().naive_utc() - chrono::Duration::from_std(CLAIM_TIMEOUT)
        .unwrap_or_default();
    if held_claim.is_some()
        && let Some(at) = deleting_at
        && at >= stale_before
    {
        return Err(SpaceDeletionError::InProgress);
    }
    sqlx::query(
        r#"UPDATE spaces
            SET "deletingAt" = clock_timestamp(), "deletionClaimId" = $2,
                "deletionAttemptId" = $3
            WHERE id = $1"#,
    )
    .bind(space_id)
    .bind(claim_id)
    .bind(attempt_id)
    .execute(&mut *tx)
    .await?;
    Ok(ClaimOutcome {
        claimed: true,
        took_over: Some(TakenOver {
            claim_id: held_claim,
            deleting_at,
            attempt_id: held_attempt,
        }),
    })
}

/// After a leftover sandbox is destroyed: clear its
/// provider handle in a transaction that first proves
/// the lease still held and the claim still ours, then
/// record the end of its time (D6). Control stays for
/// the expiry sweep, as after any lost machine.
pub async fn clear_provisioned_computer(
    pool: &PgPool,
    lease: &HeldLease,
    claimed: &Claimed<'_>,
    computer: &ClaimedComputer,
) -> SpaceDeletionResult<()> {
    let mut tx = begin(
        pool,
        "clear a destroyed sandbox's provider handle",
        Isolation::ReadCommitted,
    )
    .await?;
    crate::leases::assert_held(&mut tx, lease).await?;
    sqlx::query(
        r#"UPDATE computers
            SET state = 'stopped', "runningSince" = NULL, "providerRef" = NULL
            WHERE "spaceId" = $1 AND "homeKey" = $2 AND "providerRef" = $3
              AND EXISTS (SELECT 1 FROM spaces s
                           WHERE s.id = computers."spaceId"
                             AND s."deletionClaimId" = $4)"#,
    )
    .bind(claimed.space_id)
    .bind(&computer.home_key)
    .bind(&computer.provider_ref)
    .bind(claimed.claim_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    sqlx::query(
        r#"UPDATE computer_runs
            SET "endedAt" = CURRENT_TIMESTAMP, "endReason" = 'deleted'
            WHERE "computerId" = $1 AND "endedAt" IS NULL"#,
    )
    .bind(&computer.id)
    .execute(pool)
    .await?;
    Ok(())
}

/// D9: stop counting the space's wallet purchases still
/// waiting on the wallet owner. Approved ones keep
/// counting. Runs in the deletion's transaction.
async fn release_pending_payments(
    tx: &mut PgConnection,
    space_id: &str,
) -> SpaceDeletionResult<()> {
    sqlx::query(
        r#"UPDATE payments
            SET "releasedAt" = CURRENT_TIMESTAMP
            WHERE "releasedAt" IS NULL
              AND "operationKey" IN (
                  SELECT "operationKey" FROM purchases
                  WHERE "spaceId" = $1
                    AND status IN ('pending_approval', 'needs_action'))"#,
    )
    .bind(space_id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Before a space goes, what its non-owner members made
/// available elsewhere moves out of it (D8; TS
/// `rehomeMemberItems`, the ORG-6 P13 rehome per member).
async fn rehome_member_items(tx: &mut PgConnection, space_id: &str) -> SpaceDeletionResult<()> {
    let rows = sqlx::query(r#"SELECT "userId", role FROM space_members WHERE "spaceId" = $1"#)
        .bind(space_id)
        .fetch_all(&mut *tx)
        .await?;
    let mut members: Vec<String> = Vec::new();
    for row in &rows {
        let role: String = row.try_get("role")?;
        if !is_owner_role(&role) {
            members.push(row.try_get("userId")?);
        }
    }
    for user_id in &members {
        crate::departures::rehome::rehome_shared_items(tx, space_id, user_id).await?;
    }
    Ok(())
}

/// Delete a claimed space for one of its three callers
/// (D8): the shared body behind the member procedure
/// and ORG-21/ACC-25. `None` only when the account
/// variant finds another non-guest member meanwhile:
/// the claim is released and the space stands.
pub async fn delete_claimed_in(
    pool: &PgPool,
    space_id: &str,
    claim_id: &str,
    delete_for: DeleteFor<'_>,
    lease: Option<&HeldLease>,
) -> SpaceDeletionResult<Option<DeletedSpace>> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut tx = begin(
            pool,
            "delete a claimed space",
            Isolation::Serializable,
        )
        .await?;
        match delete_claimed_once(&mut tx, space_id, claim_id, delete_for, lease).await {
            Ok(deleted) => {
                tx.commit().await?;
                return Ok(deleted);
            }
            Err(SpaceDeletionError::Database(error)) if is_conflict(&error) && attempt < 3 => {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn delete_claimed_once(
    tx: &mut PgConnection,
    space_id: &str,
    claim_id: &str,
    delete_for: DeleteFor<'_>,
    lease: Option<&HeldLease>,
) -> SpaceDeletionResult<Option<DeletedSpace>> {
    if let Some(lease) = lease {
        crate::leases::assert_held(tx, lease).await?;
    }
    spaces::lock_space(tx, space_id)
        .await
        .map_err(|error| match error {
            spaces::SpaceError::Database(inner) => SpaceDeletionError::Database(inner),
            other => SpaceDeletionError::Database(sqlx::Error::Configuration(Box::new(
                std::io::Error::other(other.to_string()),
            ))),
        })?;

    let mut member_memberships: Vec<MemberSpace> = Vec::new();
    let mut organization_id: Option<String> = None;
    match delete_for {
        DeleteFor::Member {
            user_id,
            current_space_id,
        } => {
            let claim_row = sqlx::query(
                r#"SELECT "organizationId" FROM spaces
                   WHERE id = $1 AND "deletionClaimId" = $2"#,
            )
            .bind(space_id)
            .bind(claim_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(claim_row) = claim_row else {
                return Err(SpaceDeletionError::InProgress);
            };
            organization_id = Some(claim_row.try_get("organizationId")?);
            let target = MemberTarget {
                user_id,
                current_space_id,
                space_id,
            };
            let (_, memberships) = assert_deletable(tx, &target).await?;
            member_memberships = memberships;
            let remaining_bots: i64 =
                sqlx::query_scalar(r#"SELECT count(*) FROM bots WHERE "spaceId" = $1"#)
                    .bind(space_id)
                    .fetch_one(&mut *tx)
                    .await?;
            let provisioned: i64 = sqlx::query_scalar(
                r#"SELECT count(*) FROM computers
                   WHERE "spaceId" = $1 AND "providerRef" IS NOT NULL"#,
            )
            .bind(space_id)
            .fetch_one(&mut *tx)
            .await?;
            if remaining_bots > 0 || provisioned > 0 {
                return Err(SpaceDeletionError::InProgress);
            }
        }
        DeleteFor::Account { user_id } => {
            if other_non_guests(tx, space_id, user_id).await? > 0 {
                sqlx::query(
                    r#"UPDATE spaces
                        SET "deletingAt" = NULL, "deletionClaimId" = NULL
                        WHERE id = $1 AND "deletionClaimId" = $2"#,
                )
                .bind(space_id)
                .bind(claim_id)
                .execute(&mut *tx)
                .await?;
                return Ok(None);
            }
            let remaining_bots: i64 =
                sqlx::query_scalar(r#"SELECT count(*) FROM bots WHERE "spaceId" = $1"#)
                    .bind(space_id)
                    .fetch_one(&mut *tx)
                    .await?;
            let remaining_computers: i64 =
                sqlx::query_scalar(r#"SELECT count(*) FROM computers WHERE "spaceId" = $1"#)
                    .bind(space_id)
                    .fetch_one(&mut *tx)
                    .await?;
            if remaining_bots > 0 || remaining_computers > 0 {
                return Err(SpaceDeletionError::InProgress);
            }
        }
        DeleteFor::Organization { organization_id: org } => {
            organization_id = Some(org.to_owned());
            let remaining_bots: i64 =
                sqlx::query_scalar(r#"SELECT count(*) FROM bots WHERE "spaceId" = $1"#)
                    .bind(space_id)
                    .fetch_one(&mut *tx)
                    .await?;
            let remaining_computers: i64 =
                sqlx::query_scalar(r#"SELECT count(*) FROM computers WHERE "spaceId" = $1"#)
                    .bind(space_id)
                    .fetch_one(&mut *tx)
                    .await?;
            if remaining_bots > 0 || remaining_computers > 0 {
                return Err(SpaceDeletionError::InProgress);
            }
        }
    }

    rehome_member_items(tx, space_id).await?;
    release_pending_payments(tx, space_id).await?;
    let files = row_cascade::delete_space(tx, space_id).await?;

    let mut active_space_id: Option<String> = None;
    match delete_for {
        DeleteFor::Member {
            user_id: _,
            current_space_id,
        } => {
            if let Some(org) = &organization_id {
                sqlx::query(
                    r#"DELETE FROM member
                        WHERE "organizationId" = $1 AND role = 'guest'
                          AND NOT EXISTS (
                              SELECT 1 FROM space_members sm
                              WHERE sm."organizationId" = member."organizationId"
                                AND sm."userId" = member."userId")"#,
                )
                .bind(org)
                .execute(&mut *tx)
                .await?;
            }
            if space_id != current_space_id {
                active_space_id = Some(current_space_id.to_owned());
            } else {
                let remaining: Vec<&MemberSpace> = member_memberships
                    .iter()
                    .filter(|m| m.space_id != space_id)
                    .collect();
                let fallback = remaining
                    .iter()
                    .find(|m| m.is_default)
                    .or_else(|| remaining.first());
                let Some(fallback) = fallback else {
                    return Err(SpaceDeletionError::LastSpace);
                };
                active_space_id = Some(fallback.space_id.clone());
            }
        }
        DeleteFor::Organization { organization_id: _ } => {
            if let Some(org) = &organization_id {
                sqlx::query(
                    r#"DELETE FROM organizations
                        WHERE id = $1
                          AND NOT EXISTS (SELECT 1 FROM spaces
                                           WHERE "organizationId" = organizations.id)"#,
                )
                .bind(org)
                .execute(&mut *tx)
                .await?;
            }
        }
        DeleteFor::Account { user_id: _ } => {}
    }
    Ok(Some(DeletedSpace {
        active_space_id,
        files,
    }))
}

/// Delete a claimed space for its owner (D8/D10): the
/// member variant of `delete_claimed_in`.
pub async fn delete_claimed(
    pool: &PgPool,
    claimed: &Claimed<'_>,
    lease: &HeldLease,
) -> SpaceDeletionResult<DeletedSpace> {
    let deleted = delete_claimed_in(
        pool,
        claimed.space_id,
        claimed.claim_id,
        DeleteFor::Member {
            user_id: claimed.user_id,
            current_space_id: claimed.current_space_id,
        },
        Some(lease),
    )
    .await?;
    deleted.ok_or(SpaceDeletionError::InProgress)
}

