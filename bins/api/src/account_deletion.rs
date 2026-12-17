//! Delete an account (ACC-25): the content under its
//! lease and claims, then the identity. TS sources:
//! `apps/api/src/account/account-deletion.ts`
//! (`deleteAccountContent`, `deleteClaimedSpaces`),
//! `auth/session-hooks.ts` (`accountDeletionHooks`),
//! `cli/admin/account-delete.ts` (the operator path).
//!
//! One attempt at a time holds the account's lease;
//! renewing it keeps the claimed spaces' claims fresh.
//! The stage machine (F2–F5) decides what a failure
//! hands back: before teardown the claims restore,
//! from teardown on they expire for the next attempt,
//! a lost lease or the deadline leaves them to lapse,
//! and after the claimed spaces are gone nothing is
//! handed back.
//!
//! Seams where the owning package has not landed:
//! calendar disconnect (MTG-8) checks for standing
//! connection rows and refuses while any remain, as
//! ORG-7 does; push registrations (MSG-21) and live
//! status cards (MSG-23) end with the user row's
//! cascades; stored-file removal rides the artifact
//! store; page-share secret forgetting waits for the
//! vault store (ORG-16); agent session recordings
//! (H1) have no Rust writer today and are left out.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::PgPool;

use rakazo_db::account_deletion::{
    AccountDeletionError, Claims, delete_identity, expire_claims, full_memberships, renew_claims,
    restore_claims,
};
use rakazo_db::departures::DepartureError;
use rakazo_db::leases::{HeldLease, LeaseError, with_lease};
use rakazo_db::security_events::Caller;
use rakazo_db::space_deletion::{CLAIM_TIMEOUT, SpaceDeletionError};
use rakazo_db::system_tx::{Isolation, begin};

use crate::artifact_storage::LocalArtifactStorage;
use crate::billing_pg::BillingPg;
use crate::account_deletion_work::WorkCtx;
use crate::rpc_computer2::ComputerSupervisor;

/// The whole attempt's bound (C1): fifteen minutes in
/// all, then the deadline stops it at the next step.
const DELETION_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Who deletes the account (H4, K3, K5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeletedBy {
    SelfService,
    Operator,
}

/// How a deletion can fail; the routes answer C1/C4
/// refusals as 409 with their texts (R9), everything
/// else as a plain 500, and the admin command prints
/// the sanitised chain.
#[derive(Debug, thiserror::Error)]
pub enum DeleteAccountFailure {
    /// C1: another attempt holds the lease, or a
    /// claimed space still has bots or computers (C9).
    #[error("Space deletion is already in progress")]
    InProgress,
    /// C4: an owned organization has full members and
    /// no other owner.
    #[error("Remove the other members of your organization before deleting your account")]
    OwnedOrganizationHasMembers,
    /// C1: the fifteen minutes are over.
    #[error("Account deletion timed out")]
    TimedOut,
    /// The lease was lost mid-attempt.
    #[error("Account deletion lease lost")]
    LeaseLost,
    #[error("{0}")]
    Failed(String),
}

impl From<AccountDeletionError> for DeleteAccountFailure {
    fn from(error: AccountDeletionError) -> Self {
        match error {
            AccountDeletionError::InProgress => Self::InProgress,
            AccountDeletionError::OwnedOrganizationHasMembers => Self::OwnedOrganizationHasMembers,
            AccountDeletionError::LeaseLost => Self::LeaseLost,
            AccountDeletionError::Database(inner) => Self::Failed(inner.to_string()),
        }
    }
}

impl From<SpaceDeletionError> for DeleteAccountFailure {
    fn from(error: SpaceDeletionError) -> Self {
        match error {
            SpaceDeletionError::InProgress => Self::InProgress,
            SpaceDeletionError::Database(inner) => Self::Failed(inner.to_string()),
            other => Self::Failed(other.to_string()),
        }
    }
}

impl From<LeaseError> for DeleteAccountFailure {
    fn from(error: LeaseError) -> Self {
        match error {
            LeaseError::Held(_) => Self::InProgress,
            LeaseError::Lost(_) => Self::LeaseLost,
            LeaseError::Database(inner) => Self::Failed(inner.to_string()),
        }
    }
}

impl From<sqlx::Error> for DeleteAccountFailure {
    fn from(error: sqlx::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<DepartureError> for DeleteAccountFailure {
    fn from(error: DepartureError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<crate::bot_teardown::TeardownError> for DeleteAccountFailure {
    fn from(error: crate::bot_teardown::TeardownError) -> Self {
        Self::Failed(error.to_string())
    }
}

/// Calendar teardown (C5). Production is the standing
/// check until MTG-8's service lands.
#[async_trait::async_trait]
pub trait CalendarDisconnect: Send + Sync {
    async fn disconnect_user(&self, user_id: &str) -> Result<(), String>;
    async fn disconnect_space(&self, space_id: &str) -> Result<(), String>;
}

/// No disconnect service is wired yet (MTG-8): a
/// connection still standing refuses, as ORG-7's D7.
pub struct StandingCalendarConnections {
    pub pool: PgPool,
}

#[async_trait::async_trait]
impl CalendarDisconnect for StandingCalendarConnections {
    async fn disconnect_user(&self, user_id: &str) -> Result<(), String> {
        let remaining: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM meeting_calendar_connections
                              WHERE "userId" = $1)"#,
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        if remaining {
            tracing::warn!(
                user_id,
                "meeting calendar disconnect seam: connection rows remain"
            );
            return Err("Disconnect meeting calendars before deleting.".to_owned());
        }
        Ok(())
    }

    async fn disconnect_space(&self, space_id: &str) -> Result<(), String> {
        let remaining: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM meeting_calendar_connections
                              WHERE "spaceId" = $1)"#,
        )
        .bind(space_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        if remaining {
            tracing::warn!(
                space_id,
                "meeting calendar disconnect seam: connection rows remain"
            );
            return Err("Disconnect meeting calendars before deleting.".to_owned());
        }
        Ok(())
    }
}

/// Billing at account end (C6, H4): cancel the own
/// organizations' subscriptions, then recount seats.
#[async_trait::async_trait]
pub trait BillingCancel: Send + Sync {
    async fn cancel_for_deleted_user(&self, user_id: &str) -> Result<(), String>;
    async fn sync_seats(&self, organization_id: &str) -> Result<(), String>;
}

/// The production billing seam over [`BillingPg`].
pub struct PgBillingCancel<'a>(pub &'a BillingPg);

#[async_trait::async_trait]
impl BillingCancel for PgBillingCancel<'_> {
    async fn cancel_for_deleted_user(&self, user_id: &str) -> Result<(), String> {
        self.0
            .cancel_for_deleted_user(user_id)
            .await
            .map_err(|error| error.to_string())
    }

    async fn sync_seats(&self, organization_id: &str) -> Result<(), String> {
        self.0
            .sync_seats(organization_id)
            .await
            .map_err(|error| error.to_string())
    }
}

/// Stored-file removal (C10, C11, C9 cleanup).
#[async_trait::async_trait]
pub trait ArtifactFiles: Send + Sync {
    async fn remove(&self, space_id: &str, storage_key: &str) -> Result<(), String>;
}

/// The production file seam over the local artifact
/// store.
pub struct LocalFiles(pub LocalArtifactStorage);

#[async_trait::async_trait]
impl ArtifactFiles for LocalFiles {
    async fn remove(&self, space_id: &str, storage_key: &str) -> Result<(), String> {
        self.0.try_remove_bytes(space_id, storage_key).await
    }
}

/// Everything the deletion reaches beyond the tables.
pub struct AccountDeletionDeps<'a> {
    pub pool: &'a PgPool,
    pub supervisor: &'a dyn ComputerSupervisor,
    pub data_dir: Option<&'a Path>,
    pub calendars: &'a dyn CalendarDisconnect,
    pub billing: Option<&'a dyn BillingCancel>,
    pub files: &'a dyn ArtifactFiles,
}

/// Where an attempt has got to (F2–F5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    Preflight,
    Teardown,
    Done,
}

/// What a failed attempt hands back (F2–F5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandBack {
    None,
    Restore,
    Expire,
}

/// F2–F5 as one decision: an attempt cut off by the
/// deadline or a lost lease leaves its claims alone
/// (they lapse), except where the work already handed
/// back at a checkpoint; before teardown a failure
/// restores what it took over; from teardown on it
/// expires its claims for the next attempt; after the
/// claimed spaces nothing is handed back.
fn handback(stage: Stage, aborted: bool, already_handed_back: bool) -> HandBack {
    if already_handed_back || aborted {
        return HandBack::None;
    }
    match stage {
        Stage::Preflight => HandBack::Restore,
        Stage::Teardown => HandBack::Expire,
        Stage::Done => HandBack::None,
    }
}

/// Delete an account: its content (C1–C13), then its
/// identity (H1–H4). The routes and the operator
/// command differ only in `DeletedBy` (K4, K5).
pub struct AccountDeletion<'a> {
    deps: AccountDeletionDeps<'a>,
}

impl<'a> AccountDeletion<'a> {
    pub fn new(deps: AccountDeletionDeps<'a>) -> Self {
        Self { deps }
    }

    /// The content (C1–C13) under the account lease.
    pub async fn delete_content(&self, user_id: &str) -> Result<(), DeleteAccountFailure> {
        let pool = self.deps.pool;
        let deadline = tokio::time::Instant::now() + DELETION_TIMEOUT;
        let claim_cell: Arc<Mutex<Option<Claims>>> = Arc::new(Mutex::new(None));
        let released_cell: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stage_cell: Arc<Mutex<Stage>> = Arc::new(Mutex::new(Stage::Preflight));
        let handed_back = Arc::new(AtomicBool::new(false));
        let aborted_cell = Arc::new(AtomicBool::new(false));
        let lease_cell: Arc<Mutex<Option<HeldLease>>> = Arc::new(Mutex::new(None));

        let renew_pool = pool.clone();
        let renew_claims_cell = Arc::clone(&claim_cell);
        let renew_released = Arc::clone(&released_cell);
        let on_renew = move || {
            let pool = renew_pool.clone();
            let cell = Arc::clone(&renew_claims_cell);
            let released = Arc::clone(&renew_released);
            async move {
                let snapshot = {
                    let claims = cell.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    let released = released.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    claims.map(|claims| (claims, released))
                };
                let Some((claims, released)) = snapshot else {
                    return Ok(true);
                };
                match renew_claims(&pool, &claims, &released).await {
                    Ok(kept) => Ok(kept),
                    Err(AccountDeletionError::Database(inner)) => Err(inner),
                    Err(_) => Ok(false),
                }
            }
        };

        let deps = &self.deps;
        let work_claim = Arc::clone(&claim_cell);
        let work_released = Arc::clone(&released_cell);
        let work_stage = Arc::clone(&stage_cell);
        let work_handed = Arc::clone(&handed_back);
        let work_aborted = Arc::clone(&aborted_cell);
        let work_lease = Arc::clone(&lease_cell);
        let user = user_id.to_owned();
        let result = with_lease(
            pool,
            &format!("account-deletion:{user_id}"),
            CLAIM_TIMEOUT,
            on_renew,
            move |lease: HeldLease| {
                let claim_cell = Arc::clone(&work_claim);
                let released_cell = Arc::clone(&work_released);
                let stage_cell = Arc::clone(&work_stage);
                let handed_back = Arc::clone(&work_handed);
                let aborted_cell = Arc::clone(&work_aborted);
                let lease_cell = Arc::clone(&work_lease);
                let user = user.clone();
                async move {
                    {
                        let mut guard = lease_cell.lock().unwrap_or_else(|p| p.into_inner());
                        *guard = Some(lease.clone());
                    }
                    let ctx = WorkCtx {
                        deps,
                        lease: &lease,
                        deadline,
                        user: &user,
                        stage_cell: &stage_cell,
                        released_cell: &released_cell,
                        handed_back: &handed_back,
                        aborted_cell: &aborted_cell,
                    };
                    ctx.run(&claim_cell).await
                }
            },
        )
        .await;

        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                let aborted = {
                    let lease_lost = lease_cell
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .is_some_and(|lease| lease.lost());
                    lease_lost
                        || aborted_cell.load(Ordering::SeqCst)
                        || tokio::time::Instant::now() >= deadline
                };
                let stage = *stage_cell.lock().unwrap_or_else(|p| p.into_inner());
                let already = handed_back.load(Ordering::SeqCst);
                let claimed_now = {
                    claim_cell.lock().unwrap_or_else(|p| p.into_inner()).clone()
                };
                if let Some(claims) = claimed_now {
                    let outcome = match handback(stage, aborted, already) {
                        HandBack::Restore => restore_claims(
                            pool,
                            &claims.claim_id,
                            &claims.attempt_id,
                            &claims.taken_over,
                        )
                        .await
                        .map_err(DeleteAccountFailure::from),
                        HandBack::Expire => {
                            expire_claims(pool, &claims.claim_id, &claims.attempt_id)
                                .await
                                .map_err(DeleteAccountFailure::from)
                        }
                        HandBack::None => Ok(()),
                    };
                    if let Err(handback_error) = outcome {
                        tracing::error!(%handback_error, "account deletion claim hand-back failed");
                    }
                }
                Err(error)
            }
        }
    }

    /// H1–H4: the seams, the identity transaction, and
    /// the events and seats after it.
    pub async fn finish(
        &self,
        user_id: &str,
        by: DeletedBy,
    ) -> Result<(), DeleteAccountFailure> {
        self.finish_inner(user_id, by, None).await
    }

    /// Content, then the identity (the route and the
    /// command alike). For the operator the full
    /// memberships are read first, before the content
    /// changes them, as TS's command does (K5).
    pub async fn delete(&self, user_id: &str, by: DeletedBy) -> Result<(), DeleteAccountFailure> {
        let organizations = if by == DeletedBy::Operator {
            let mut conn = self.deps.pool.acquire().await?;
            Some(full_memberships(&mut conn, user_id).await?)
        } else {
            None
        };
        self.delete_content(user_id).await?;
        self.finish_inner(user_id, by, organizations).await
    }

    async fn finish_inner(
        &self,
        user_id: &str,
        by: DeletedBy,
        organizations: Option<Vec<String>>,
    ) -> Result<(), DeleteAccountFailure> {
        let pool = self.deps.pool;
        // H1: recordings have no Rust writer (open
        // point 3); push registrations and live status
        // cards cascade with the user row, and their
        // services (MSG-21, MSG-23) are not wired yet.
        tracing::warn!(user_id, "push registration removal seam (MSG-21)");
        tracing::warn!(user_id, "live status card end seam (MSG-23)");

        let organization_ids = match organizations {
            Some(ids) => ids,
            None => {
                let mut conn = pool.acquire().await?;
                full_memberships(&mut conn, user_id).await?
            }
        };

        if by == DeletedBy::Operator {
            // K4: the person's devices are revoked
            // before the rows go, logged on failure.
            let _ = rakazo_db::paired_devices::revoke_all(pool, &Caller::default(), user_id)
                .await;
        }

        // H3: one transaction.
        let mut tx = begin(pool, "delete account identity", Isolation::ReadCommitted).await?;
        delete_identity(&mut tx, user_id).await?;
        let deleted = sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if deleted.rows_affected() == 0 {
            // A repeat after success changes nothing (F6).
            return Ok(());
        }

        // H4: the event after the row is gone, then
        // the seats of every organization of H2. For
        // the operator, one audit event per organization
        // first (K5). Failures are logged; the answer
        // stays.
        let (metadata, caller) = match by {
            DeletedBy::Operator => {
                let mut map = serde_json::Map::new();
                map.insert(
                    "by".to_owned(),
                    serde_json::Value::String("operator".to_owned()),
                );
                (map, Caller::default())
            }
            DeletedBy::SelfService => (serde_json::Map::new(), Caller::default()),
        };
        let event = rakazo_db::security_events::SecurityEvent::new(
            "auth.account.deleted",
            &caller,
            &metadata,
        )
        .with_user_space(Some(user_id), None);
        rakazo_db::security_events::record(pool, &event).await;
        if by == DeletedBy::Operator {
            for organization_id in &organization_ids {
                let mut audit = rakazo_db::audit_events::AuditEvent::new(
                    "auth.account.deleted",
                    rakazo_db::audit_events::AuditActor::system(Some("operator")),
                );
                audit.organization_id = Some(organization_id.clone());
                audit.target = Some(
                    rakazo_db::audit_events::AuditTarget::new("user").with_id(Some(user_id)),
                );
                rakazo_db::audit_events::record(pool, &audit).await;
            }
        }
        if let Some(billing) = self.deps.billing {
            for organization_id in &organization_ids {
                if let Err(error) = billing.sync_seats(organization_id).await {
                    tracing::warn!(%error, organization_id, "seat sync after account deletion failed");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod stage_tests {
    use super::{HandBack, Stage, handback};

    #[test]
    fn f2_preflight_failure_restores() {
        assert_eq!(handback(Stage::Preflight, false, false), HandBack::Restore);
    }

    #[test]
    fn f3_teardown_failure_expires() {
        assert_eq!(handback(Stage::Teardown, false, false), HandBack::Expire);
    }

    #[test]
    fn f5_done_failure_hands_back_nothing() {
        assert_eq!(handback(Stage::Done, false, false), HandBack::None);
    }

    #[test]
    fn f4_aborted_leaves_claims_to_lapse() {
        assert_eq!(handback(Stage::Preflight, true, false), HandBack::None);
        assert_eq!(handback(Stage::Teardown, true, false), HandBack::None);
        assert_eq!(handback(Stage::Done, true, false), HandBack::None);
    }

    #[test]
    fn checkpoint_handback_is_not_repeated() {
        assert_eq!(handback(Stage::Preflight, false, true), HandBack::None);
        assert_eq!(handback(Stage::Teardown, false, true), HandBack::None);
    }
}
