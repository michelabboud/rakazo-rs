//! The account-deletion attempt's teardown work
//! (ACC-25, C2–C13): claims, guards, departures, bot
//! and computer teardown, the claimed spaces' final
//! deletes, private pages and rows, and the legacy
//! team-home folders. Split from `account_deletion`
//! along the work/lease boundary.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use sqlx::Row as _;

use rakazo_db::account_deletion::{
    Claims, delete_member_pages, delete_private_rows, own_organizations, private_files,
    restore_claims,
};
use rakazo_db::bot_lifecycle::LifecycleBot;
use rakazo_db::departures::{Departing, DepartureError, DepartureKind, depart};
use rakazo_db::leases::HeldLease;
use rakazo_db::space_deletion::{DeleteFor, delete_claimed_in};
use rakazo_db::system_tx::{Isolation, begin};

use crate::account_deletion::{AccountDeletionDeps, DeleteAccountFailure, Stage};
use crate::bot_teardown::{DestroyOptions, TeardownDeps, destroy_bot, remove_agent_home};
use crate::departure_effects::{DepartureDeps, after_departure};
use crate::rpc_computer2::{SupervisorCall, SupervisorError};

/// One bot or sandbox teardown's bound, as ORG-7's:
/// a hung destroy would otherwise keep renewing.
const TEARDOWN_TIMEOUT_MS: u64 = 120_000;

pub(crate) fn teardown_timeout() -> Duration {
    match std::env::var("SPACE_TEARDOWN_TIMEOUT_MS") {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(ms) if ms > 0 => Duration::from_millis(ms),
            _ => Duration::from_millis(TEARDOWN_TIMEOUT_MS),
        },
        Err(_) => Duration::from_millis(TEARDOWN_TIMEOUT_MS),
    }
}

/// The attempt's work (C2–C13) with its abort state:
/// the lease lost, or the deadline gone.
pub(crate) struct WorkCtx<'a> {
    pub(crate) deps: &'a AccountDeletionDeps<'a>,
    pub(crate) lease: &'a HeldLease,
    pub(crate) deadline: tokio::time::Instant,
    pub(crate) user: &'a str,
    pub(crate) stage_cell: &'a Arc<Mutex<Stage>>,
    pub(crate) released_cell: &'a Arc<Mutex<Vec<String>>>,
    pub(crate) handed_back: &'a AtomicBool,
    pub(crate) aborted_cell: &'a AtomicBool,
}

impl WorkCtx<'_> {
    fn aborted(&self) -> Option<DeleteAccountFailure> {
        if tokio::time::Instant::now() >= self.deadline {
            return Some(DeleteAccountFailure::TimedOut);
        }
        if self.lease.lost() {
            return Some(DeleteAccountFailure::LeaseLost);
        }
        None
    }

    fn check_aborted(&self) -> Result<(), DeleteAccountFailure> {
        match self.aborted() {
            Some(failure) => Err(failure),
            None => Ok(()),
        }
    }

    fn set_stage(&self, stage: Stage) {
        *self.stage_cell.lock().unwrap_or_else(|p| p.into_inner()) = stage;
    }

    /// F4's checkpoints: cut off right after the claims
    /// (C3) or after billing (C6), hand back first,
    /// then end.
    async fn hand_back_at_checkpoint(
        &self,
        claims: &Claims,
    ) -> Result<(), DeleteAccountFailure> {
        if self.aborted().is_none() {
            return Ok(());
        }
        restore_claims(
            self.deps.pool,
            &claims.claim_id,
            &claims.attempt_id,
            &claims.taken_over,
        )
        .await?;
        self.handed_back.store(true, Ordering::SeqCst);
        Err(self.aborted().expect("checked above"))
    }

    /// Whether the lease row no longer carries our
    /// fence (stolen or lapsed): probed while the work
    /// is failing, before the lease is released, so
    /// the catch can tell a lost lease (F4) from an
    /// ordinary failure at the same step. The renewal
    /// tick would learn it too, but up to a minute
    /// later.
    async fn lease_gone(&self) -> bool {
        let held: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM leases
                              WHERE "key" = $1 AND fence = $2
                                AND "expiresAt" > clock_timestamp())"#,
        )
        .bind(&self.lease.key)
        .bind(self.lease.fence)
        .fetch_one(self.deps.pool)
        .await
        .unwrap_or(false);
        !held
    }

    pub(crate) async fn run(
        &self,
        claim_cell: &Arc<Mutex<Option<Claims>>>,
    ) -> Result<(), DeleteAccountFailure> {
        match self.run_inner(claim_cell).await {
            Ok(()) => Ok(()),
            Err(error) => {
                if self.lease_gone().await {
                    self.aborted_cell.store(true, Ordering::SeqCst);
                }
                Err(error)
            }
        }
    }

    async fn run_inner(
        &self,
        claim_cell: &Arc<Mutex<Option<Claims>>>,
    ) -> Result<(), DeleteAccountFailure> {
        let pool = self.deps.pool;
        // C2/C3: claim the spaces that go with the account.
        let claims = rakazo_db::account_deletion::claim_leaving(pool, self.user).await?;
        self.hand_back_at_checkpoint(&claims).await?;
        *claim_cell.lock().unwrap_or_else(|p| p.into_inner()) = Some(claims.clone());

        // C4, checked once the claims hold.
        {
            let mut conn = pool.acquire().await?;
            self.assert_owned(&mut conn).await?;
        }
        self.check_aborted()?;

        // C5: calendars — the person's, then each claimed space's.
        self.deps
            .calendars
            .disconnect_user(self.user)
            .await
            .map_err(DeleteAccountFailure::Failed)?;
        self.check_aborted()?;
        settle_all(
            claims
                .spaces
                .iter()
                .map(|space_id| {
                    let calendars = self.deps.calendars;
                    let space_id = space_id.clone();
                    async move {
                        calendars
                            .disconnect_space(&space_id)
                            .await
                            .map_err(DeleteAccountFailure::Failed)
                    }
                })
                .collect(),
        )
        .await?;
        self.check_aborted()?;

        // C6: billing, under the claims.
        if let Some(billing) = self.deps.billing {
            billing
                .cancel_for_deleted_user(self.user)
                .await
                .map_err(DeleteAccountFailure::Failed)?;
        }
        self.hand_back_at_checkpoint(&claims).await?;

        self.set_stage(Stage::Teardown);

        // C7: leave every space outside the own
        // organizations, each followed by its effects.
        self.leave_invited_spaces().await?;
        self.check_aborted()?;

        // C8: the person's bots and all bots of claimed
        // spaces, then the computers by the same rule.
        let bots = self.leaving_bots(&claims.spaces).await?;
        settle_all(
            bots.iter()
                .map(|bot| async move {
                    self.timed_destroy_bot(bot).await?;
                    Ok::<(), DeleteAccountFailure>(())
                })
                .collect(),
        )
        .await?;
        self.check_aborted()?;
        let computers = self.leaving_computers(&claims.spaces).await?;
        settle_all(
            computers
                .iter()
                .map(|computer| self.delete_unused(computer))
                .collect(),
        )
        .await?;

        // C9: each claimed space's final delete.
        for space_id in &claims.spaces {
            self.check_aborted()?;
            let deleted = delete_claimed_in(
                pool,
                space_id,
                &claims.claim_id,
                DeleteFor::Account {
                    user_id: self.user,
                },
                Some(self.lease),
            )
            .await?;
            let Some(deleted) = deleted else {
                // Someone joined: given up, and released
                // from the renewal's list (F1).
                self.released_cell
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(space_id.clone());
                continue;
            };
            for key in &deleted.files.artifact_keys {
                if let Err(error) = self.deps.files.remove(space_id, key).await {
                    tracing::error!(%error, storage_key = %key, "space file cleanup");
                }
            }
            if let Some(data_dir) = self.deps.data_dir {
                for home_key in &deleted.files.home_keys {
                    if let Err(error) = remove_agent_home(data_dir, home_key) {
                        tracing::warn!(%error, home_key = %home_key, "space home removal seam");
                    }
                }
            }
            for secret in &deleted.files.page_share_secrets {
                tracing::warn!(
                    secret_id = %secret.id,
                    "page share secret forget seam (vault store pending)"
                );
            }
        }
        self.set_stage(Stage::Done);

        // C10: the person's pages in spaces that stay.
        let (secrets, images) = {
            let mut tx = begin(pool, "delete account member pages", Isolation::ReadCommitted)
                .await?;
            let pages = delete_member_pages(&mut tx, self.lease, self.user, &claims.spaces).await?;
            tx.commit().await?;
            pages
        };
        for (space_id, storage_key) in &images {
            if let Err(error) = self.deps.files.remove(space_id, storage_key).await {
                tracing::error!(%error, storage_key = %storage_key, "page picture cleanup");
            }
        }
        for secret in &secrets {
            tracing::warn!(
                secret_id = %secret.id,
                "page share secret forget seam (vault store pending)"
            );
        }

        // C11: private chats' files first; a failure
        // ends the attempt so a repeat finds them again.
        let files = private_files(pool, self.user, &claims.spaces).await?;
        self.check_aborted()?;
        settle_all(
            files
                .iter()
                .map(|(space_id, storage_key)| {
                    let files = self.deps.files;
                    async move {
                        files
                            .remove(space_id, storage_key)
                            .await
                            .map_err(DeleteAccountFailure::Failed)
                    }
                })
                .collect(),
        )
        .await?;

        // C12: the private rows, in one transaction.
        {
            let mut tx = begin(pool, "delete account private rows", Isolation::ReadCommitted)
                .await?;
            delete_private_rows(&mut tx, self.lease, self.user, &claims.spaces).await?;
            tx.commit().await?;
        }

        // C13: deleted bots' legacy team-home folders.
        self.check_aborted()?;
        let deletions: Vec<(String, String)> = sqlx::query_as(
            r#"SELECT id, "spaceId" FROM bot_deletions
               WHERE "deletedByUserId" = $1 AND NOT ("spaceId" = ANY($2))"#,
        )
        .bind(self.user)
        .bind(&claims.spaces)
        .fetch_all(pool)
        .await?;
        let mut by_space: HashMap<String, Vec<String>> = HashMap::new();
        for (id, space_id) in deletions {
            by_space.entry(space_id).or_default().push(id);
        }
        settle_all(
            by_space
                .iter()
                .map(|(space_id, bot_ids)| self.remove_legacy_home(space_id, bot_ids))
                .collect(),
        )
        .await?;
        Ok(())
    }

    /// C4 through the db layer's guard.
    async fn assert_owned(&self, conn: &mut sqlx::PgConnection) -> Result<(), DeleteAccountFailure> {
        rakazo_db::account_deletion::assert_no_owned_organization_with_members(conn, self.user)
            .await?;
        Ok(())
    }

    /// C7: leave the spaces outside the own
    /// organizations; not-a-member and
    /// owner-cannot-leave go on.
    async fn leave_invited_spaces(&self) -> Result<(), DeleteAccountFailure> {
        let pool = self.deps.pool;
        let mut conn = pool.acquire().await?;
        let own = own_organizations(&mut conn, self.user).await?;
        let rows: Vec<(String, String)> = sqlx::query_as(
            r#"SELECT sm."spaceId", s."organizationId" FROM space_members sm
               JOIN spaces s ON s.id = sm."spaceId"
               WHERE sm."userId" = $1
               ORDER BY sm."createdAt" ASC, sm.id ASC"#,
        )
        .bind(self.user)
        .fetch_all(&mut *conn)
        .await?;
        drop(conn);
        let effects = DepartureDeps {
            pool,
            supervisor: self.deps.supervisor,
        };
        for (space_id, organization_id) in rows {
            if own.iter().any(|org| org == &organization_id) {
                continue;
            }
            match depart(
                pool,
                &Departing {
                    space_id: &space_id,
                    user_id: self.user,
                    kind: DepartureKind::AccountDeleted,
                },
            )
            .await
            {
                Ok(departure) => {
                    after_departure(&effects, &space_id, self.user, self.user, &departure).await;
                }
                Err(DepartureError::MemberNotFound | DepartureError::CannotLeaveOwner) => {
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// C8's bot load: the person's bots and all bots of
    /// claimed spaces.
    async fn leaving_bots(&self, claimed_spaces: &[String]) -> Result<Vec<LifecycleBot>, DeleteAccountFailure> {
                let rows = sqlx::query(
            r#"SELECT id, "userId", "spaceId", name, "archivedAt", "computerId", "webhookSecretId"
               FROM bots
               WHERE "userId" = $1 OR "spaceId" = ANY($2)
               ORDER BY "createdAt" ASC, id ASC"#,
        )
        .bind(self.user)
        .bind(claimed_spaces)
        .fetch_all(self.deps.pool)
        .await?;
        let mut bots = Vec::with_capacity(rows.len());
        for row in &rows {
            bots.push(LifecycleBot {
                id: row.try_get("id")?,
                space_id: row.try_get("spaceId")?,
                user_id: row.try_get("userId")?,
                name: row.try_get("name")?,
                archived_at: row.try_get("archivedAt")?,
                computer_id: row.try_get("computerId")?,
                webhook_secret_id: row.try_get("webhookSecretId")?,
            });
        }
        Ok(bots)
    }

    /// One bot's strict teardown under the time bound.
    async fn timed_destroy_bot(&self, bot: &LifecycleBot) -> Result<(), DeleteAccountFailure> {
        let deps = TeardownDeps {
            pool: self.deps.pool,
            supervisor: self.deps.supervisor,
            data_dir: self.deps.data_dir,
        };
        match tokio::time::timeout(
            teardown_timeout(),
            destroy_bot(
                &deps,
                bot,
                self.user,
                DestroyOptions {
                    delete_memories: true,
                    strict: true,
                },
            ),
        )
        .await
        {
            Ok(result) => result.map(|_| ()).map_err(DeleteAccountFailure::from),
            Err(_) => Err(DeleteAccountFailure::Failed(
                "Bot teardown timed out".to_owned(),
            )),
        }
    }

    /// C8's computer load: the person's computers and
    /// those of claimed spaces.
    async fn leaving_computers(
        &self,
        claimed_spaces: &[String],
    ) -> Result<Vec<LeavingComputer>, DeleteAccountFailure> {
                let rows = sqlx::query(
            r#"SELECT id, "spaceId", "homeKey", kind, "providerRef", "memberBotId"
               FROM computers
               WHERE "userId" = $1 OR "spaceId" = ANY($2)
               ORDER BY "createdAt" ASC, id ASC"#,
        )
        .bind(self.user)
        .bind(claimed_spaces)
        .fetch_all(self.deps.pool)
        .await?;
        let mut computers = Vec::with_capacity(rows.len());
        for row in &rows {
            computers.push(LeavingComputer {
                id: row.try_get("id")?,
                space_id: row.try_get("spaceId")?,
                home_key: row.try_get("homeKey")?,
                kind: row.try_get("kind")?,
                provider_ref: row.try_get("providerRef")?,
                member_bot_id: row.try_get("memberBotId")?,
            });
        }
        Ok(computers)
    }

    /// C8: destroy a computer no bot still uses; one
    /// another person's bot still uses stays, warned.
    async fn delete_unused(&self, computer: &LeavingComputer) -> Result<(), DeleteAccountFailure> {
        let pool = self.deps.pool;
        let in_use: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM bots WHERE "computerId" = $1)"#,
        )
        .bind(&computer.id)
        .fetch_one(pool)
        .await?;
        if in_use || computer.member_bot_id.is_some() {
            tracing::warn!(computer_id = %computer.id, "account.delete.computer_in_use");
            return Ok(());
        }
        if let Some(provider_ref) = &computer.provider_ref {
            let call = SupervisorCall {
                bot_id: String::new(),
                computer_id: computer.id.clone(),
                space_id: computer.space_id.clone(),
                user_id: self.user.to_owned(),
                kind: computer.kind.clone(),
                provider_ref: Some(provider_ref.clone()),
                home_path: None,
                control_token: None,
                screen_lease_id: None,
            };
            match tokio::time::timeout(teardown_timeout(), self.deps.supervisor.destroy(&call)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    return Err(DeleteAccountFailure::Failed(supervisor_message(&error)));
                }
                Err(_) => {
                    return Err(DeleteAccountFailure::Failed(
                        "Computer teardown timed out".to_owned(),
                    ));
                }
            }
        }
        // End any open run record; failures only log.
        if let Err(error) = sqlx::query(
            r#"UPDATE computer_runs
               SET "endedAt" = clock_timestamp(), "endReason" = 'deleted'
               WHERE "computerId" = $1 AND "endedAt" IS NULL"#,
        )
        .bind(&computer.id)
        .execute(pool)
        .await
        {
            tracing::error!(%error, computer_id = %computer.id, "computer.run_record_failed");
        }
        if let Some(data_dir) = self.deps.data_dir {
            remove_agent_home(data_dir, &computer.home_key)?;
        }
        let mut tx = begin(pool, "delete unused computer", Isolation::ReadCommitted).await?;
        rakazo_db::leases::assert_held(&mut tx, self.lease).await?;
        sqlx::query(
            r#"DELETE FROM computers
               WHERE id = $1 AND "providerRef" IS NOT DISTINCT FROM $2
                 AND "memberBotId" IS NULL
                 AND NOT EXISTS (SELECT 1 FROM bots WHERE "computerId" = $1)"#,
        )
        .bind(&computer.id)
        .bind(&computer.provider_ref)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// C13: remove deleted bots' folders and browser
    /// profiles from the space's legacy team home.
    async fn remove_legacy_home(
        &self,
        space_id: &str,
        bot_ids: &[String],
    ) -> Result<(), DeleteAccountFailure> {
        let Some(data_dir) = self.deps.data_dir else {
            return Ok(());
        };
        let home_key = format!("team-{space_id}");
        let legacy: Option<(String, String, String)> = sqlx::query_as(
            r#"SELECT scope, kind, "homeKey" FROM computers WHERE "homeKey" = $1"#,
        )
        .bind(&home_key)
        .fetch_optional(self.deps.pool)
        .await?;
        let Some((scope, kind, home_key)) = legacy else {
            return Ok(());
        };
        if scope != "team" {
            return Ok(());
        }
        let owns = rakazo_adapters::computer_providers::descriptor(&kind)
            .map(|def| def.capabilities.server_owns_stored_team_home)
            .unwrap_or(false);
        if !owns {
            return Ok(());
        }
        let root = data_dir.join("homes").join(&home_key);
        for bot_id in bot_ids {
            if is_team_bot_folder_name(bot_id) {
                remove_folder(&root.join("bots").join(bot_id))?;
            }
            let profile = team_browser_profile_name(bot_id);
            remove_folder(&root.join(".browser-profiles").join(profile))?;
        }
        Ok(())
    }
}

/// A computer of the leaving set (DELETABLE_COMPUTER_SELECT).
struct LeavingComputer {
    id: String,
    space_id: String,
    home_key: String,
    kind: String,
    provider_ref: Option<String>,
    member_bot_id: Option<String>,
}

fn supervisor_message(error: &SupervisorError) -> String {
    match error {
        SupervisorError::Busy(message)
        | SupervisorError::Gone(message)
        | SupervisorError::NotFound(message)
        | SupervisorError::Unavailable(message)
        | SupervisorError::ProvisionLimit(message) => message.clone(),
    }
}

/// Runs every teardown, then fails with the first
/// error so a retry finishes the rest (TS `settleAll`).
async fn settle_all<T, F>(work: Vec<F>) -> Result<Vec<T>, DeleteAccountFailure>
where
    F: std::future::Future<Output = Result<T, DeleteAccountFailure>>,
{
    let results = futures_util::future::join_all(work).await;
    let mut values = Vec::with_capacity(results.len());
    let mut first_error: Option<DeleteAccountFailure> = None;
    for result in results {
        match result {
            Ok(value) => values.push(value),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(values),
    }
}

/// TS `isTeamBotFolderName`: exactly one folder name.
fn is_team_bot_folder_name(bot_id: &str) -> bool {
    !bot_id.is_empty()
        && bot_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// TS `teamBrowserProfileName`: the bot's profile
/// folder under `.browser-profiles`.
fn team_browser_profile_name(bot_id: &str) -> String {
    let digest = Sha256::digest(bot_id.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("chromium-bot-{}", &hex[..32])
}

/// Remove one folder tree; already-gone counts as done.
fn remove_folder(path: &Path) -> Result<(), DeleteAccountFailure> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DeleteAccountFailure::Failed(error.to_string())),
    }
}

