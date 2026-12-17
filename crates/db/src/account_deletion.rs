//! Delete an account's content (ACC-25): claim the
//! spaces that go with the account, remove its pages
//! and private rows in spaces that stay, and clear its
//! identity before the user row goes. TS sources:
//! `packages/db/src/spaces/spaces.ts`
//! (`personalOrganizationIds`, `claimSpacesLeavingWithAccount`,
//! `restoreSpaceDeletionClaims`, `expireSpaceDeletionClaims`,
//! `renewAccountDeletionClaims`), `organization-members.ts`
//! (`assertNoOwnedOrganizationWithMembers`,
//! `fullMembershipOrganizationIds`),
//! `account/account-deletion.ts` (`clearAccountIdentity`),
//! `artifacts/page-shares.ts` (`deletePageShareSecrets`).

use chrono::NaiveDateTime;
use sqlx::{PgConnection, PgPool, Row};

use crate::leases::{HeldLease, LeaseError};
use crate::lifecycle_mail::is_owner_role;
use crate::row_cascade::PageShareSecret;
use crate::space_deletion::{SpaceDeletionError, claim_in};
use crate::system_tx::{Isolation, begin, is_conflict};

/// How an account deletion's database work can fail
/// (C1, C4); the service maps texts.
#[derive(Debug, thiserror::Error)]
pub enum AccountDeletionError {
    /// Another deletion's fresh claim holds a space
    /// (TS `SpaceDeletionInProgressError`).
    #[error("Space deletion is already in progress")]
    InProgress,
    /// An owned organization still has full members and
    /// no other owner (C4).
    #[error("Remove the other members of your organization before deleting your account")]
    OwnedOrganizationHasMembers,
    /// The attempt's lease is gone (C10/C12 assert).
    #[error("the account deletion lease is lost")]
    LeaseLost,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

impl From<SpaceDeletionError> for AccountDeletionError {
    fn from(error: SpaceDeletionError) -> Self {
        match error {
            SpaceDeletionError::InProgress => Self::InProgress,
            SpaceDeletionError::Database(inner) => Self::Database(inner),
            other => Self::Database(sqlx::Error::Configuration(Box::new(
                std::io::Error::other(other.to_string()),
            ))),
        }
    }
}

impl From<LeaseError> for AccountDeletionError {
    fn from(error: LeaseError) -> Self {
        match error {
            LeaseError::Database(inner) => Self::Database(inner),
            LeaseError::Held(_) | LeaseError::Lost(_) => Self::LeaseLost,
        }
    }
}

pub type AccountDeletionResult<T> = Result<T, AccountDeletionError>;

/// The claim state one space held before this attempt
/// took it over, so a rollback restores it (C3).
#[derive(Clone, Debug)]
pub struct TakenOverSpace {
    pub space_id: String,
    pub claim_id: Option<String>,
    pub deleting_at: Option<NaiveDateTime>,
    pub attempt_id: Option<String>,
}

/// What `claim_leaving` claimed for one attempt.
#[derive(Clone, Debug)]
pub struct Claims {
    pub claim_id: String,
    pub attempt_id: String,
    pub spaces: Vec<String>,
    pub taken_over: Vec<TakenOverSpace>,
}

/// Organizations that go with this account: where the
/// person is a full member and everybody else is a
/// guest (S:725-743).
pub async fn own_organizations(
    conn: &mut PgConnection,
    user_id: &str,
) -> AccountDeletionResult<Vec<String>> {
    let rows = sqlx::query(
        r#"SELECT m."organizationId" AS org FROM member m
           WHERE m."userId" = $1 AND m.role <> 'guest'
             AND NOT EXISTS (
               SELECT 1 FROM member o
               WHERE o."organizationId" = m."organizationId"
                 AND o."userId" <> $1 AND o.role <> 'guest')"#,
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .iter()
        .map(|row| row.try_get::<String, _>("org").unwrap_or_default())
        .collect())
}

/// Organizations where the person is a full member
/// (H2): read before the rows go, so seats recount
/// after.
pub async fn full_memberships(
    conn: &mut PgConnection,
    user_id: &str,
) -> AccountDeletionResult<Vec<String>> {
    let rows = sqlx::query(
        r#"SELECT "organizationId" FROM member
           WHERE "userId" = $1 AND role <> 'guest'"#,
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .iter()
        .map(|row| row.try_get::<String, _>("organizationId").unwrap_or_default())
        .collect())
}

/// Refuses deleting the account of an organization's
/// only owner while other full members belong to it
/// (C4, checked after the claims).
pub async fn assert_no_owned_organization_with_members(
    conn: &mut PgConnection,
    user_id: &str,
) -> AccountDeletionResult<()> {
    let owned: Vec<String> = sqlx::query_scalar(
        r#"SELECT "organizationId" FROM member
           WHERE "userId" = $1 AND role LIKE '%owner%'"#,
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    for organization_id in owned {
        let roles: Vec<String> = sqlx::query_scalar(
            r#"SELECT role FROM member
               WHERE "organizationId" = $1 AND "userId" <> $2 AND role <> 'guest'"#,
        )
        .bind(&organization_id)
        .bind(user_id)
        .fetch_all(&mut *conn)
        .await?;
        if !roles.is_empty() && !roles.iter().any(|role| is_owner_role(role)) {
            return Err(AccountDeletionError::OwnedOrganizationHasMembers);
        }
    }
    Ok(())
}

/// Claim the spaces that go with this account (C2, C3):
/// every space of its own organizations, spaces whose
/// only member it is, spaces elsewhere where its role
/// is exactly owner, and spaces an earlier attempt
/// claimed. Each claim is its own serializable
/// transaction; one failure gives back the claims
/// taken so far.
pub async fn claim_leaving(pool: &PgPool, user_id: &str) -> AccountDeletionResult<Claims> {
    let mut conn = pool.acquire().await?;
    let own = own_organizations(&mut conn, user_id).await?;
    drop(conn);
    let claim_id = format!("account-deletion:{user_id}");
    let attempt_id: String =
        sqlx::query_scalar("SELECT gen_random_uuid()::text").fetch_one(pool).await?;
    let candidates: Vec<String> = sqlx::query_scalar(
        r#"SELECT s.id FROM spaces s
           WHERE s."organizationId" = ANY($1)
              OR (EXISTS (SELECT 1 FROM space_members sm
                          WHERE sm."spaceId" = s.id AND sm."userId" = $2)
                  AND NOT EXISTS (SELECT 1 FROM space_members sm2
                                  WHERE sm2."spaceId" = s.id AND sm2."userId" <> $2))
              OR EXISTS (SELECT 1 FROM space_members sm
                         WHERE sm."spaceId" = s.id AND sm."userId" = $2 AND sm.role = 'owner')
              OR s."deletionClaimId" = $3
           ORDER BY s."createdAt" ASC, s.id ASC"#,
    )
    .bind(&own)
    .bind(user_id)
    .bind(&claim_id)
    .fetch_all(pool)
    .await?;

    let mut spaces: Vec<String> = Vec::new();
    let mut taken_over: Vec<TakenOverSpace> = Vec::new();
    let mut failure: Option<AccountDeletionError> = None;
    for space_id in &candidates {
        match claim_one(pool, space_id, &claim_id, user_id, &attempt_id).await {
            Ok((true, took)) => {
                spaces.push(space_id.clone());
                if let Some(took) = took {
                    taken_over.push(TakenOverSpace {
                        space_id: space_id.clone(),
                        claim_id: took.claim_id,
                        deleting_at: took.deleting_at,
                        attempt_id: took.attempt_id,
                    });
                }
            }
            Ok((false, _)) => {}
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    if let Some(error) = failure {
        restore_claims(pool, &claim_id, &attempt_id, &taken_over).await?;
        return Err(error);
    }
    Ok(Claims {
        claim_id,
        attempt_id,
        spaces,
        taken_over,
    })
}

/// One space's claim in its own serializable
/// transaction, repeated up to three times on a
/// serialization failure or deadlock.
async fn claim_one(
    pool: &PgPool,
    space_id: &str,
    claim_id: &str,
    user_id: &str,
    attempt_id: &str,
) -> AccountDeletionResult<(bool, Option<crate::space_deletion::TakenOver>)> {
    let mut last = AccountDeletionError::InProgress;
    for attempt in 0..3 {
        let mut tx = begin(
            pool,
            "claim a space leaving with an account",
            Isolation::Serializable,
        )
        .await?;
        match claim_in(
            &mut tx,
            space_id,
            claim_id,
            Some(user_id),
            true,
            Some(attempt_id),
        )
        .await
        .map_err(AccountDeletionError::from)
        {
            Ok(outcome) => {
                tx.commit().await?;
                return Ok((outcome.claimed, outcome.took_over));
            }
            Err(AccountDeletionError::Database(ref inner)) if is_conflict(inner) && attempt < 2 => {
                last = AccountDeletionError::Database(sqlx::Error::Io(std::io::Error::other(
                    "serialization conflict",
                )));
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    Err(last)
}

/// Give back the claims this attempt took over (F2):
/// each space still carrying this attempt's id gets
/// the state it replaced.
pub async fn restore_claims(
    pool: &PgPool,
    claim_id: &str,
    attempt_id: &str,
    taken_over: &[TakenOverSpace],
) -> AccountDeletionResult<()> {
    if taken_over.is_empty() {
        return Ok(());
    }
    let mut tx = begin(pool, "restore account deletion claims", Isolation::ReadCommitted).await?;
    for taken in taken_over {
        sqlx::query(
            r#"UPDATE spaces
               SET "deletionClaimId" = $4, "deletingAt" = $5, "deletionAttemptId" = $6
               WHERE id = $1 AND "deletionClaimId" = $2 AND "deletionAttemptId" = $3"#,
        )
        .bind(&taken.space_id)
        .bind(claim_id)
        .bind(attempt_id)
        .bind(&taken.claim_id)
        .bind(taken.deleting_at)
        .bind(&taken.attempt_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Hand this attempt's claims to the next attempt at
/// once by expiring them (F3).
pub async fn expire_claims(
    pool: &PgPool,
    claim_id: &str,
    attempt_id: &str,
) -> AccountDeletionResult<()> {
    sqlx::query(
        r#"UPDATE spaces SET "deletingAt" = '1970-01-01 00:00:00'::timestamp
           WHERE "deletionClaimId" = $1 AND "deletionAttemptId" = $2"#,
    )
    .bind(claim_id)
    .bind(attempt_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Keep this attempt's claims fresh (F1): refresh
/// `deletingAt` on the claimed, not released spaces
/// of this claim and attempt, in one transaction.
/// False only when another claim holds one of them.
pub async fn renew_claims(
    pool: &PgPool,
    claims: &Claims,
    released: &[String],
) -> AccountDeletionResult<bool> {
    let ids: Vec<&String> = claims
        .spaces
        .iter()
        .filter(|space_id| !released.iter().any(|r| r == *space_id))
        .collect();
    if ids.is_empty() {
        return Ok(true);
    }
    let mut tx = begin(pool, "renew account deletion claims", Isolation::ReadCommitted).await?;
    sqlx::query(
        r#"UPDATE spaces SET "deletingAt" = clock_timestamp()
           WHERE id = ANY($1) AND "deletionClaimId" = $2 AND "deletionAttemptId" = $3"#,
    )
    .bind(&ids)
    .bind(&claims.claim_id)
    .bind(&claims.attempt_id)
    .execute(&mut *tx)
    .await?;
    let taken_over: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM spaces
           WHERE id = ANY($1) AND "deletionClaimId" IS NOT NULL
             AND NOT ("deletionClaimId" = $2 AND "deletionAttemptId" = $3)"#,
    )
    .bind(&ids)
    .bind(&claims.claim_id)
    .bind(&claims.attempt_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(taken_over == 0)
}

/// The person's pages in spaces that stay (C10): end
/// their links, delete the secret rows, read the
/// picture keys, delete the pages — after proving the
/// lease held. Returns the deleted share secrets and
/// the (space, storage key) pictures to remove after.
pub async fn delete_member_pages(
    tx: &mut PgConnection,
    lease: &HeldLease,
    user_id: &str,
    excluded_spaces: &[String],
) -> AccountDeletionResult<(Vec<PageShareSecret>, Vec<(String, String)>)> {
    crate::leases::assert_held(&mut *tx, lease).await?;
    sqlx::query(
        r#"UPDATE pages SET visibility = 'private', "shareTokenHash" = NULL
           WHERE "userId" = $1 AND NOT ("spaceId" = ANY($2))"#,
    )
    .bind(user_id)
    .bind(excluded_spaces)
    .execute(&mut *tx)
    .await?;
    let rows = sqlx::query(
        r#"SELECT s.id, s.ciphertext FROM secrets s
           JOIN pages p ON p."shareSecretId" = s.id
           WHERE p."userId" = $1 AND NOT (p."spaceId" = ANY($2))"#,
    )
    .bind(user_id)
    .bind(excluded_spaces)
    .fetch_all(&mut *tx)
    .await?;
    let secrets: Vec<PageShareSecret> = rows
        .iter()
        .map(|row| PageShareSecret {
            id: row.try_get("id").unwrap_or_default(),
            ciphertext: row.try_get("ciphertext").unwrap_or_default(),
        })
        .collect();
    if !secrets.is_empty() {
        let ids: Vec<String> = secrets.iter().map(|s| s.id.clone()).collect();
        sqlx::query(r#"DELETE FROM secrets WHERE id = ANY($1)"#)
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
    }
    let images: Vec<(String, String)> = sqlx::query_as(
        r#"SELECT pi."spaceId", pi."storageKey" FROM page_images pi
           JOIN pages p ON p.id = pi."pageId"
           WHERE p."userId" = $1 AND NOT (p."spaceId" = ANY($2))"#,
    )
    .bind(user_id)
    .bind(excluded_spaces)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query(
        r#"DELETE FROM pages
           WHERE "userId" = $1 AND NOT ("spaceId" = ANY($2))"#,
    )
    .bind(user_id)
    .bind(excluded_spaces)
    .execute(&mut *tx)
    .await?;
    Ok((secrets, images))
}

/// The stored files of the person's private chats in
/// spaces that stay (C11), read before their rows go.
pub async fn private_files(
    pool: &PgPool,
    user_id: &str,
    excluded_spaces: &[String],
) -> AccountDeletionResult<Vec<(String, String)>> {
    let rows = sqlx::query_as(
        r#"SELECT "spaceId", "storageKey" FROM artifacts
           WHERE "memberUserId" = $1 AND NOT ("spaceId" = ANY($2))
             AND "storageKey" IS NOT NULL
           ORDER BY id"#,
    )
    .bind(user_id)
    .bind(excluded_spaces)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// The person's private rows in spaces that stay
/// (C12): artifacts, routines, scratchpad, memory
/// documents, suggestions, threads, collections and
/// taught skills, in one transaction that first
/// proves the lease held.
pub async fn delete_private_rows(
    tx: &mut PgConnection,
    lease: &HeldLease,
    user_id: &str,
    excluded_spaces: &[String],
) -> AccountDeletionResult<()> {
    crate::leases::assert_held(&mut *tx, lease).await?;
    for table in [
        "artifacts",
        "routines",
        "scratchpad_items",
        "member_memory_documents",
        "threads",
        "collections",
        "taught_skills",
    ] {
        let sql = format!(
            r#"DELETE FROM "{table}"
               WHERE "memberUserId" = $1 AND NOT ("spaceId" = ANY($2))"#
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(user_id)
            .bind(excluded_spaces)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        r#"DELETE FROM memory_suggestions
           WHERE "proposerUserId" = $1 AND NOT ("spaceId" = ANY($2))"#,
    )
    .bind(user_id)
    .bind(excluded_spaces)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Clear the identity's own records before the user
/// row goes (H3): its messaging identities, and its
/// own organizations read again. The user row's
/// cascades take the rest (accounts, sessions,
/// passkeys, members).
pub async fn delete_identity(
    conn: &mut PgConnection,
    user_id: &str,
) -> AccountDeletionResult<()> {
    let organizations = own_organizations(&mut *conn, user_id).await?;
    sqlx::query(r#"DELETE FROM messaging_identities WHERE "userId" = $1"#)
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    if !organizations.is_empty() {
        sqlx::query(r#"DELETE FROM organization WHERE id = ANY($1)"#)
            .bind(&organizations)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}
