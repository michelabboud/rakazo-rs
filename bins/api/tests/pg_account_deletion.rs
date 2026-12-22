//! ACC-25 acceptance (content): delete an account
//! through the service with fake supervisor, calendar,
//! billing and file store. Cases 1–13, 19, 20 from
//! the plan, plus the step-6 inventory of user-column
//! tables no cascade reaches. Gated like the other
//! `pg_*` suites.

#![allow(dead_code, clippy::too_many_arguments, clippy::redundant_closure)]

#[path = "support/billing_stub.rs"]
mod billing_stub;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::PgPool;
use tokio::sync::Notify;

use rakazo_api::account_deletion::{
    AccountDeletion, AccountDeletionDeps, ArtifactFiles, BillingCancel, CalendarDisconnect,
    DeletedBy, DeleteAccountFailure,
};
use rakazo_api::rpc_computer2::{
    ComputerSupervisor, FakeSupervisor, ScreenSession, SupervisorCall, SupervisorError,
};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// Run one test body against a fresh migrated throwaway
/// database (the production-migration template),
/// dropping it afterwards even on panic.
async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let _ = test_url();
    pg_test_schema::with_schema(move |pool| exercise(pool)).await;
}

// ---------- seeds ----------

async fn seed_user(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", "updatedAt")
           VALUES ($1, 'User', $2, true, now())"#,
    )
    .bind(id)
    .bind(format!("{id}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_org(pool: &PgPool, org: &str) {
    sqlx::query(
        "INSERT INTO organization (id, name, slug, \"createdAt\") VALUES ($1, 'Org', $1, now())",
    )
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_member(pool: &PgPool, org: &str, user: &str, role: &str) {
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now())
           ON CONFLICT ("organizationId", "userId") DO UPDATE SET role = EXCLUDED.role"#,
    )
    .bind(format!("mem-{org}-{user}"))
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_space(pool: &PgPool, space: &str, org: &str, is_default: bool) {
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, $2, 'Space', now(), $3)"#,
    )
    .bind(space)
    .bind(org)
    .bind(is_default)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_space_member(pool: &PgPool, space: &str, org: &str, user: &str, role: &str) {
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())
           ON CONFLICT ("spaceId", "userId") DO UPDATE SET role = EXCLUDED.role"#,
    )
    .bind(format!("sm-{space}-{user}"))
    .bind(space)
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_bot(pool: &PgPool, bot: &str, space: &str, owner: &str) {
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Bot', '#101010', 'shared', now(), now())"#,
    )
    .bind(bot)
    .bind(space)
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_computer(
    pool: &PgPool,
    id: &str,
    space: &str,
    user: &str,
    scope: &str,
    scope_key: &str,
    provider_ref: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", kind, "providerRef", scope, "scopeKey", "homeKey", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'boat', $4, $5, $6, $7, now(), now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(provider_ref)
    .bind(scope)
    .bind(scope_key)
    .bind(format!("home-{id}"))
    .execute(pool)
    .await
    .unwrap();
}

/// An owned organization with one default space whose
/// only member is the owner.
async fn seed_own_org(pool: &PgPool, org: &str, space: &str, user: &str) {
    seed_org(pool, org).await;
    seed_member(pool, org, user, "owner").await;
    seed_space(pool, space, org, true).await;
    seed_space_member(pool, space, org, user, "owner").await;
}

async fn exists(pool: &PgPool, sql: &str, id: &str) -> bool {
    sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(sql.to_owned()))
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap_or(false)
}

async fn user_exists(pool: &PgPool, user: &str) -> bool {
    exists(pool, r#"SELECT EXISTS(SELECT 1 FROM "user" WHERE id = $1)"#, user).await
}

/// (claim id, attempt id, deletingAt is the 1970 epoch)
async fn space_claim(pool: &PgPool, space: &str) -> (Option<String>, Option<String>, bool) {
    let row: (Option<String>, Option<String>, Option<chrono::NaiveDateTime>) = sqlx::query_as(
        r#"SELECT "deletionClaimId", "deletionAttemptId", "deletingAt" FROM spaces WHERE id = $1"#,
    )
    .bind(space)
    .fetch_one(pool)
    .await
    .unwrap();
    let epoch = chrono::DateTime::from_timestamp(0, 0)
        .expect("epoch in range")
        .naive_utc();
    (row.0, row.1, row.2 == Some(epoch))
}

// ---------- fakes ----------

struct FakeCalendars {
    fail_user: AtomicBool,
}

impl FakeCalendars {
    fn new() -> Self {
        Self { fail_user: AtomicBool::new(false) }
    }
}

#[async_trait::async_trait]
impl CalendarDisconnect for FakeCalendars {
    async fn disconnect_user(&self, _user_id: &str) -> Result<(), String> {
        if self.fail_user.load(Ordering::SeqCst) {
            return Err("calendars are down".to_owned());
        }
        Ok(())
    }
    async fn disconnect_space(&self, _space_id: &str) -> Result<(), String> {
        Ok(())
    }
}

type HookFuture = Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

type CancelHook = Arc<dyn Fn(&str) -> HookFuture + Send + Sync>;
type DestroyHook = Arc<dyn Fn(&SupervisorCall) -> HookFuture + Send + Sync>;

struct FakeBilling {
    fail_cancel: AtomicBool,
    cancels: Mutex<Vec<String>>,
    seats: Mutex<Vec<String>>,
    on_cancel: Mutex<Option<CancelHook>>,
}

impl FakeBilling {
    fn new() -> Self {
        Self {
            fail_cancel: AtomicBool::new(false),
            cancels: Mutex::new(Vec::new()),
            seats: Mutex::new(Vec::new()),
            on_cancel: Mutex::new(None),
        }
    }
}

#[async_trait::async_trait]
impl BillingCancel for FakeBilling {
    async fn cancel_for_deleted_user(&self, user_id: &str) -> Result<(), String> {
        self.cancels.lock().unwrap().push(user_id.to_owned());
        let hook = { self.on_cancel.lock().unwrap().clone() };
        if let Some(hook) = hook {
            hook(user_id).await;
        }
        if self.fail_cancel.load(Ordering::SeqCst) {
            return Err("billing is down".to_owned());
        }
        Ok(())
    }
    async fn sync_seats(&self, organization_id: &str) -> Result<(), String> {
        self.seats.lock().unwrap().push(organization_id.to_owned());
        Ok(())
    }
}

struct FakeFiles {
    removed: Mutex<Vec<(String, String)>>,
    fail: Mutex<HashSet<String>>,
}

impl FakeFiles {
    fn new() -> Self {
        Self {
            removed: Mutex::new(Vec::new()),
            fail: Mutex::new(HashSet::new()),
        }
    }
    fn fail_key(&self, key: &str) {
        self.fail.lock().unwrap().insert(key.to_owned());
    }
    fn unfail(&self) {
        self.fail.lock().unwrap().clear();
    }
}

#[async_trait::async_trait]
impl ArtifactFiles for FakeFiles {
    async fn remove(&self, space_id: &str, storage_key: &str) -> Result<(), String> {
        if self.fail.lock().unwrap().contains(storage_key) {
            return Err(format!("cannot remove {storage_key}"));
        }
        self.removed
            .lock()
            .unwrap()
            .push((space_id.to_owned(), storage_key.to_owned()));
        Ok(())
    }
}

/// A supervisor delegating to the fake, with a failing
/// computer, a one-shot blocking destroy, and a hook.
struct HookSupervisor {
    inner: FakeSupervisor,
    fail: Mutex<HashSet<String>>,
    block_first: AtomicBool,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    hook: Mutex<Option<DestroyHook>>,
}

impl HookSupervisor {
    fn new() -> Self {
        Self {
            inner: FakeSupervisor::new(),
            fail: Mutex::new(HashSet::new()),
            block_first: AtomicBool::new(false),
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            hook: Mutex::new(None),
        }
    }
    fn fail_computer(&self, id: &str) {
        self.fail.lock().unwrap().insert(id.to_owned());
    }
    fn unfail_all(&self) {
        self.fail.lock().unwrap().clear();
    }
    fn set_hook<F>(&self, hook: F)
    where
        F: Fn(&SupervisorCall) -> HookFuture + Send + Sync + 'static,
    {
        *self.hook.lock().unwrap() = Some(Arc::new(hook));
    }
    fn destroy_calls(&self) -> Vec<String> {
        self.inner
            .calls()
            .into_iter()
            .filter(|call| call.starts_with("destroy"))
            .collect()
    }
}

#[async_trait::async_trait]
impl ComputerSupervisor for HookSupervisor {
    async fn boot(&self, call: &SupervisorCall) -> Result<Option<String>, SupervisorError> {
        self.inner.boot(call).await
    }
    async fn stop(&self, call: &SupervisorCall) -> Result<(), SupervisorError> {
        self.inner.stop(call).await
    }
    async fn connect_screen(
        &self,
        call: &SupervisorCall,
        interactive: bool,
    ) -> Result<ScreenSession, SupervisorError> {
        self.inner.connect_screen(call, interactive).await
    }
    async fn connect_terminal(
        &self,
        call: &SupervisorCall,
    ) -> Result<Option<String>, SupervisorError> {
        self.inner.connect_terminal(call).await
    }
    async fn observe(
        &self,
        call: &SupervisorCall,
    ) -> Result<Option<rakazo_api::rpc_computer2::PreviewImage>, SupervisorError> {
        self.inner.observe(call).await
    }
    async fn apply_input(
        &self,
        call: &SupervisorCall,
        mapped: &serde_json::Value,
    ) -> Result<(), SupervisorError> {
        self.inner.apply_input(call, mapped).await
    }
    async fn cancel_run_work(
        &self,
        call: &SupervisorCall,
        computer_id: &str,
        run_id: &str,
    ) -> Result<(), SupervisorError> {
        self.inner.cancel_run_work(call, computer_id, run_id).await
    }
    async fn release_screen(
        &self,
        call: &SupervisorCall,
        cancel: bool,
    ) -> Result<(), SupervisorError> {
        self.inner.release_screen(call, cancel).await
    }
    async fn verify_provider(
        &self,
        provider: &str,
        values: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), SupervisorError> {
        self.inner.verify_provider(provider, values).await
    }
    fn sign_in_url(&self, provider: &str, user_id: &str) -> Result<String, SupervisorError> {
        self.inner.sign_in_url(provider, user_id)
    }
    fn exchange_sign_in(
        &self,
        provider: &str,
        code: &str,
    ) -> Result<(), SupervisorError> {
        self.inner.exchange_sign_in(provider, code)
    }
    async fn destroy(&self, call: &SupervisorCall) -> Result<(), SupervisorError> {
        if self.block_first.swap(false, Ordering::SeqCst) {
            self.entered.notify_waiters();
            self.release.notified().await;
        }
        let hook = { self.hook.lock().unwrap().clone() };
        if let Some(hook) = hook {
            hook(call).await;
        }
        if self.fail.lock().unwrap().contains(&call.computer_id) {
            return Err(SupervisorError::Unavailable("machine failed".to_owned()));
        }
        self.inner.destroy(call).await
    }
}

struct Fixture {
    calendars: Arc<FakeCalendars>,
    billing: Arc<FakeBilling>,
    files: Arc<FakeFiles>,
    supervisor: Arc<HookSupervisor>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            calendars: Arc::new(FakeCalendars::new()),
            billing: Arc::new(FakeBilling::new()),
            files: Arc::new(FakeFiles::new()),
            supervisor: Arc::new(HookSupervisor::new()),
        }
    }

    fn service<'a>(&'a self, pool: &'a PgPool) -> AccountDeletion<'a> {
        AccountDeletion::new(AccountDeletionDeps {
            pool,
            supervisor: &*self.supervisor,
            data_dir: None,
            calendars: &*self.calendars,
            billing: Some(&*self.billing),
            files: &*self.files,
        })
    }
}

// Case 1: own organization (two spaces, a guest in
// one), an owned space elsewhere with a teammate, a
// membership as member and one as guest elsewhere.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn full_deletion() {
    with_database(|pool| async move {
        for user in ["user_1", "user_2", "user_3"] {
            seed_user(&pool, user).await;
        }
        // Own organization: user_1 owner, user_3 guest.
        seed_org(&pool, "org_own").await;
        seed_member(&pool, "org_own", "user_1", "owner").await;
        seed_member(&pool, "org_own", "user_3", "guest").await;
        seed_space(&pool, "space_own_a", "org_own", true).await;
        seed_space_member(&pool, "space_own_a", "org_own", "user_1", "owner").await;
        seed_space(&pool, "space_own_b", "org_own", false).await;
        seed_space_member(&pool, "space_own_b", "org_own", "user_1", "owner").await;
        seed_space_member(&pool, "space_own_b", "org_own", "user_3", "guest").await;
        seed_bot(&pool, "bot_own", "space_own_a", "user_1").await;

        // Teammate's organization where user_1 owns a space.
        seed_org(&pool, "org_other").await;
        seed_member(&pool, "org_other", "user_2", "owner").await;
        seed_member(&pool, "org_other", "user_1", "member").await;
        seed_space(&pool, "space_shared", "org_other", true).await;
        seed_space_member(&pool, "space_shared", "org_other", "user_2", "member").await;
        seed_space_member(&pool, "space_shared", "org_other", "user_1", "owner").await;
        seed_bot(&pool, "bot_shared_mine", "space_shared", "user_1").await;
        seed_bot(&pool, "bot_shared_theirs", "space_shared", "user_2").await;

        // Membership as a plain member elsewhere.
        seed_org(&pool, "org_member").await;
        seed_member(&pool, "org_member", "user_2", "owner").await;
        seed_member(&pool, "org_member", "user_1", "member").await;
        seed_space(&pool, "space_member_only", "org_member", true).await;
        seed_space_member(&pool, "space_member_only", "org_member", "user_2", "owner").await;
        seed_space_member(&pool, "space_member_only", "org_member", "user_1", "member").await;
        seed_bot(&pool, "bot_by_me", "space_member_only", "user_1").await;

        // Guest membership elsewhere.
        seed_org(&pool, "org_guest").await;
        seed_member(&pool, "org_guest", "user_2", "owner").await;
        seed_member(&pool, "org_guest", "user_1", "guest").await;
        seed_space(&pool, "space_guest", "org_guest", true).await;
        seed_space_member(&pool, "space_guest", "org_guest", "user_2", "owner").await;
        seed_space_member(&pool, "space_guest", "org_guest", "user_1", "guest").await;

        let fx = Fixture::new();
        fx.service(&pool).delete("user_1", DeletedBy::SelfService).await.unwrap();

        assert!(!user_exists(&pool, "user_1").await);
        assert!(user_exists(&pool, "user_2").await);
        assert!(user_exists(&pool, "user_3").await);
        // Own organization and its spaces are gone.
        assert!(!exists(&pool, "SELECT EXISTS(SELECT 1 FROM organization WHERE id = $1)", "org_own").await);
        assert!(!exists(&pool, "SELECT EXISTS(SELECT 1 FROM spaces WHERE id = $1)", "space_own_a").await);
        assert!(!exists(&pool, "SELECT EXISTS(SELECT 1 FROM spaces WHERE id = $1)", "space_own_b").await);
        assert!(!exists(&pool, "SELECT EXISTS(SELECT 1 FROM bots WHERE id = $1)", "bot_own").await);
        // The owned space stays with the teammate and
        // its bots; the departing user's bot is theirs now.
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM spaces WHERE id = $1)", "space_shared").await);
        let owner: Option<String> = sqlx::query_scalar(
            r#"SELECT "userId" FROM space_members WHERE "spaceId" = 'space_shared' AND role = 'owner'"#,
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(owner.as_deref(), Some("user_2"));
        let mine: String = sqlx::query_scalar(
            r#"SELECT "userId" FROM bots WHERE id = 'bot_shared_mine'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(mine, "user_2");
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM bots WHERE id = $1)", "bot_shared_theirs").await);
        // The plain-membership space stays; its bot by
        // the departed person is the owner's now.
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM spaces WHERE id = $1)", "space_member_only").await);
        let by_me: String = sqlx::query_scalar(
            r#"SELECT "userId" FROM bots WHERE id = 'bot_by_me'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(by_me, "user_2");
        // The guest space is untouched apart from the
        // departed membership.
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM spaces WHERE id = $1)", "space_guest").await);
        let still_member: bool = sqlx::query_scalar(
            r#"SELECT EXISTS(SELECT 1 FROM space_members WHERE "spaceId" = 'space_guest' AND "userId" = 'user_1')"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!still_member);
    })
    .await;
}

// Case 2: an organization with a full member and no
// other owner refuses (claims given back); with a
// second owner it goes through and seats recount.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn owned_org_guard_and_seats() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_2").await;
        seed_own_org(&pool, "org_1", "space_1", "user_1").await;
        seed_member(&pool, "org_1", "user_2", "member").await;
        seed_space_member(&pool, "space_1", "org_1", "user_2", "member").await;
        seed_bot(&pool, "bot_1", "space_1", "user_1").await;

        let fx = Fixture::new();
        let refused = fx.service(&pool).delete("user_1", DeletedBy::SelfService).await;
        assert!(
            matches!(refused, Err(DeleteAccountFailure::OwnedOrganizationHasMembers)),
            "{refused:?}"
        );
        assert!(user_exists(&pool, "user_1").await);
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM bots WHERE id = $1)", "bot_1").await);
        assert!(fx.supervisor.destroy_calls().is_empty());
        let (claim, _, _) = space_claim(&pool, "space_1").await;
        assert_eq!(claim, None, "the claim was given back");

        sqlx::query("UPDATE member SET role = 'owner' WHERE \"userId\" = 'user_2'")
            .execute(&pool)
            .await
            .unwrap();
        fx.service(&pool).delete("user_1", DeletedBy::SelfService).await.unwrap();
        assert!(!user_exists(&pool, "user_1").await);
        assert_eq!(fx.billing.seats.lock().unwrap().clone(), vec!["org_1".to_owned()]);
    })
    .await;
}

// Case 3: calendar failure — billing not called, no
// bot touched, claims as before.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn calendar_failure_restores() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_own_org(&pool, "org_1", "space_1", "user_1").await;
        seed_bot(&pool, "bot_1", "space_1", "user_1").await;
        let fx = Fixture::new();
        fx.calendars.fail_user.store(true, Ordering::SeqCst);
        let result = fx.service(&pool).delete_content("user_1").await;
        assert!(matches!(result, Err(DeleteAccountFailure::Failed(_))), "{result:?}");
        assert!(fx.billing.cancels.lock().unwrap().is_empty());
        assert!(fx.supervisor.destroy_calls().is_empty());
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM bots WHERE id = $1)", "bot_1").await);
        let (claim, _, _) = space_claim(&pool, "space_1").await;
        assert_eq!(claim, None);
    })
    .await;
}

// Case 4: billing failure — the same, and an earlier
// attempt's claim on one space stays.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn billing_failure_keeps_earlier_claim() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_org(&pool, "org_1").await;
        seed_member(&pool, "org_1", "user_1", "owner").await;
        seed_space(&pool, "space_a", "org_1", true).await;
        seed_space_member(&pool, "space_a", "org_1", "user_1", "owner").await;
        seed_space(&pool, "space_b", "org_1", false).await;
        seed_space_member(&pool, "space_b", "org_1", "user_1", "owner").await;
        sqlx::query(
            r#"UPDATE spaces
               SET "deletingAt" = clock_timestamp() - interval '6 minutes',
                   "deletionClaimId" = 'account-deletion:user_1',
                   "deletionAttemptId" = 'earlier_attempt'
               WHERE id = 'space_a'"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let fx = Fixture::new();
        fx.billing.fail_cancel.store(true, Ordering::SeqCst);
        let result = fx.service(&pool).delete_content("user_1").await;
        assert!(matches!(result, Err(DeleteAccountFailure::Failed(_))), "{result:?}");
        assert!(fx.supervisor.destroy_calls().is_empty());
        let (claim_a, attempt_a, _) = space_claim(&pool, "space_a").await;
        assert_eq!(claim_a.as_deref(), Some("account-deletion:user_1"));
        assert_eq!(attempt_a.as_deref(), Some("earlier_attempt"), "the earlier claim stays");
        let (claim_b, _, _) = space_claim(&pool, "space_b").await;
        assert_eq!(claim_b, None, "this attempt's claim was given back");
    })
    .await;
}

// Case 5: a checkout opened while billing is being
// cancelled is refused, because the space is claimed.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn checkout_refused_while_cancelling() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_own_org(&pool, "org_1", "space_1", "user_1").await;
        seed_own_org(&pool, "org_2", "space_2", "user_1").await;

        // The real billing service over the emulator:
        // the probe goes through its checkout route.
        let emu = Arc::new(rakazo_adapters::billing::emulator::BillingEmulator::new(
            rakazo_adapters::billing::emulator::BillingEmulatorOptions {
                model_credits: true,
                ..Default::default()
            },
        ));
        let stub = Arc::new(billing_stub::StubProvider::new(emu));
        stub.customer_gate.disarm();
        stub.checkout_gate.disarm();
        let provider: Arc<dyn rakazo_adapters::billing::BillingProvider> = stub.clone();
        let billing_pg = rakazo_api::billing_pg::BillingPg::new(
            pool.clone(),
            Some(provider),
            "https://app.example".to_owned(),
        );
        let probe_result: Arc<Mutex<Option<(axum::http::StatusCode, serde_json::Value)>>> =
            Arc::new(Mutex::new(None));
        let fx = Fixture::new();
        {
            let billing_pg = billing_pg.clone();
            let probe_result = Arc::clone(&probe_result);
            *fx.billing.on_cancel.lock().unwrap() = Some(Arc::new(move |_user_id: &str| {
                let billing_pg = billing_pg.clone();
                let probe_result = Arc::clone(&probe_result);
                Box::pin(async move {
                    let actor = rakazo_contracts::ids::Actor {
                        user_id: rakazo_contracts::ids::Id::new("user_1").unwrap(),
                        space_id: rakazo_contracts::ids::Id::new("space_1").unwrap(),
                        email: "user_1@example.test".to_owned(),
                        is_deployment_owner: false,
                    };
                    let ctx = rakazo_api::auth_guard::ActorContext {
                        actor,
                        session_id: Some("session_1".to_owned()),
                        space_paused: Some(false),
                        user_labs: vec![],
                        browser_session_cookie: None,
                        native_session_id: None,
                    };
                    let app = rakazo_api::billing_pg::merge_guarded(
                        axum::Router::new(),
                        &Some(billing_pg),
                    )
                    .layer(axum::Extension(ctx));
                    let res = tower::ServiceExt::oneshot(
                        app,
                        axum::http::Request::builder()
                            .method("POST")
                            .uri("/rpc/billing/checkout")
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(r#"{"json":{}}"#))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                    let status = res.status();
                    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
                    let value: serde_json::Value =
                        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
                    *probe_result.lock().unwrap() = Some((status, value));
                })
            }));
        }
        fx.service(&pool).delete("user_1", DeletedBy::SelfService).await.unwrap();
        let (status, body) = probe_result.lock().unwrap().clone().expect("probe ran");
        assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "Organization is being deleted");
        assert!(!user_exists(&pool, "user_1").await);
    })
    .await;
}

// Case 6: a machine fails — the error expires the
// claims; the next call finishes at once; a third
// changes nothing (F3, F6).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn machine_failure_expires_then_resumes() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_2").await;
        seed_own_org(&pool, "org_own", "space_own", "user_1").await;
        seed_org(&pool, "org_stay").await;
        seed_member(&pool, "org_stay", "user_2", "owner").await;
        seed_member(&pool, "org_stay", "user_1", "member").await;
        seed_space(&pool, "space_stay", "org_stay", true).await;
        seed_space_member(&pool, "space_stay", "org_stay", "user_2", "owner").await;
        seed_space_member(&pool, "space_stay", "org_stay", "user_1", "member").await;
        seed_computer(&pool, "computer_c", "space_stay", "user_1", "member", "user_1", Some("ref_c")).await;

        let fx = Fixture::new();
        fx.supervisor.fail_computer("computer_c");
        let failed = fx.service(&pool).delete("user_1", DeletedBy::SelfService).await;
        assert!(matches!(failed, Err(DeleteAccountFailure::Failed(_))), "{failed:?}");
        assert!(user_exists(&pool, "user_1").await);
        let (claim, _attempt, expired) = space_claim(&pool, "space_own").await;
        assert_eq!(claim.as_deref(), Some("account-deletion:user_1"));
        assert!(expired, "the claim was handed to the next attempt at once (1970)");

        fx.supervisor.unfail_all();
        fx.service(&pool).delete("user_1", DeletedBy::SelfService).await.unwrap();
        assert!(!user_exists(&pool, "user_1").await);
        assert!(!exists(&pool, "SELECT EXISTS(SELECT 1 FROM computers WHERE id = $1)", "computer_c").await);

        // A repeat after success changes nothing.
        fx.service(&pool).delete("user_1", DeletedBy::SelfService).await.unwrap();
        assert!(!user_exists(&pool, "user_1").await);
    })
    .await;
}

// Case 7: private chats, collections, lessons,
// routines and memory of the person in a space that
// stays are gone, the other's stay; pages with link
// secrets and pictures are gone. A file that cannot
// be removed ends the attempt with its row in place.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn private_content_removed() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_2").await;
        seed_own_org(&pool, "org_own", "space_own", "user_1").await;
        seed_org(&pool, "org_stay").await;
        seed_member(&pool, "org_stay", "user_2", "owner").await;
        seed_member(&pool, "org_stay", "user_1", "member").await;
        seed_space(&pool, "space_stay", "org_stay", true).await;
        seed_space_member(&pool, "space_stay", "org_stay", "user_2", "owner").await;
        seed_space_member(&pool, "space_stay", "org_stay", "user_1", "member").await;
        seed_bot(&pool, "bot_stay", "space_stay", "user_2").await;
        seed_bot(&pool, "bot_mine_stay", "space_stay", "user_1").await;

        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "userId", "memberUserId", "memberBotId", "createdAt")
               VALUES ('thread_mine', 'space_stay', 'user_1', 'user_1', 'bot_mine_stay', now()),
                      ('thread_theirs', 'space_stay', 'user_2', 'user_2', 'bot_stay', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO artifacts (id, "spaceId", "userId", "memberUserId", name, "mimeType", size, hash, "storageKey", "createdAt")
               VALUES ('artifact_mine', 'space_stay', 'user_1', 'user_1', 'a.txt', 'text/plain', 3, 'h1', 'key_mine', now()),
                      ('artifact_theirs', 'space_stay', 'user_2', 'user_2', 'b.txt', 'text/plain', 3, 'h2', 'key_theirs', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO collections (id, "spaceId", "memberUserId", name, fields, views, "createdAt", "updatedAt")
               VALUES ('collection_mine', 'space_stay', 'user_1', 'C', '[]'::jsonb, '[]'::jsonb, now(), now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO routines (id, "botId", "userId", "spaceId", "memberUserId", name, prompt, crons, "updatedAt")
               VALUES ('routine_mine', 'bot_stay', 'user_1', 'space_stay', 'user_1', 'R', 'do it', '{}', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO scratchpad_items (id, "botId", "userId", "spaceId", "memberUserId", title, status, notes, "updatedAt")
               VALUES ('scratch_mine', 'bot_stay', 'user_1', 'space_stay', 'user_1', 'S', 'open', '', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO member_memory_documents (id, "spaceId", "botId", "memberUserId", path, content, revision, "updatedAt")
               VALUES ('memdoc_mine', 'space_stay', 'bot_stay', 'user_1', 'm.md', 'hi', 1, now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO memory_suggestions (id, "spaceId", "botId", "proposerUserId", content, status, "updatedAt")
               VALUES ('suggestion_mine', 'space_stay', 'bot_stay', 'user_1', 'try this', 'pending', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO taught_skills (id, "botId", "userId", "spaceId", "memberUserId", goal, status, "updatedAt")
               VALUES ('skill_mine', 'bot_stay', 'user_1', 'space_stay', 'user_1', 'goal', 'draft', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO secrets (id, kind, ciphertext, "organizationId")
               VALUES ('secret_1', 'page_share', 'sealed', 'org_stay')"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO pages (id, "spaceId", "userId", title, visibility, "currentVersion", "shareSecretId", "shareTokenHash")
               VALUES ('page_mine', 'space_stay', 'user_1', 'Page', 'public', 1, 'secret_1', 'hash1')"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO page_images (id, "pageId", "spaceId", hash, "mimeType", width, height, size, "storageKey")
               VALUES ('image_1', 'page_mine', 'space_stay', 'ih', 'image/png', 10, 10, 5, 'img_key_1')"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let fx = Fixture::new();
        fx.files.fail_key("key_mine");
        let failed = fx.service(&pool).delete("user_1", DeletedBy::SelfService).await;
        assert!(matches!(failed, Err(DeleteAccountFailure::Failed(_))), "{failed:?}");
        // The file's row is still there for the retry.
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM artifacts WHERE id = $1)", "artifact_mine").await);
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM threads WHERE id = $1)", "thread_mine").await);

        fx.files.unfail();
        fx.service(&pool).delete("user_1", DeletedBy::SelfService).await.unwrap();
        for (table, id) in [
            ("threads", "thread_mine"),
            ("artifacts", "artifact_mine"),
            ("collections", "collection_mine"),
            ("routines", "routine_mine"),
            ("scratchpad_items", "scratch_mine"),
            ("member_memory_documents", "memdoc_mine"),
            ("memory_suggestions", "suggestion_mine"),
            ("taught_skills", "skill_mine"),
            ("pages", "page_mine"),
            ("secrets", "secret_1"),
        ] {
            let gone: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT NOT EXISTS (SELECT 1 FROM \"{table}\" WHERE id = $1)"
            )))
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(gone, "{table} {id} should be gone");
        }
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM threads WHERE id = $1)", "thread_theirs").await);
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM artifacts WHERE id = $1)", "artifact_theirs").await);
        let removed = fx.files.removed.lock().unwrap().clone();
        assert!(removed.contains(&("space_stay".to_owned(), "key_mine".to_owned())), "{removed:?}");
    })
    .await;
}

// Case 8: after success, no row names the person
// except the ones that stay on purpose (events), the
// vault keys are shredded by trigger, and the
// calendar connection is marked by the trigger with
// its disconnect job queued.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn no_user_rows_remain() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_2").await;
        seed_own_org(&pool, "org_own", "space_own", "user_1").await;
        seed_org(&pool, "org_stay").await;
        seed_member(&pool, "org_stay", "user_2", "owner").await;
        seed_member(&pool, "org_stay", "user_1", "member").await;
        seed_space(&pool, "space_stay", "org_stay", true).await;
        seed_space_member(&pool, "space_stay", "org_stay", "user_2", "owner").await;
        seed_space_member(&pool, "space_stay", "org_stay", "user_1", "member").await;

        sqlx::query(
            r#"INSERT INTO messaging_identities (id, address, "userId", "spaceId", "botId", provider, "updatedAt")
               VALUES ('identity_1', '+10000000000', 'user_1', 'space_own', 'bot_own', 'telegram', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO account (id, "accountId", "providerId", "userId", "createdAt", "updatedAt")
               VALUES ('account_1', 'acc_1', 'credential', 'user_1', now(), now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO session (id, "expiresAt", token, "updatedAt", "userId")
               VALUES ('session_1', now() + interval '1 day', 'tok_1', now(), 'user_1')"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO passkey (id, "publicKey", "userId", "credentialID", counter, "deviceType", "backedUp")
               VALUES ('passkey_1', 'pk', 'user_1', 'cred_1', 0, 'single_device', false)"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO space_keys (id, "spaceId", version, "masterKeyId", "wrappedKey")
               VALUES ('vkey_1', 'user:user_1', 1, 'mk_1', 'wrapped')"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO meeting_calendar_connections (id, "spaceId", "userId", provider, "externalCalendarId")
               VALUES ('conn_1', 'space_stay', 'user_1', 'google', 'cal_1')"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO security_events (id, type, "userId", "createdAt")
               VALUES ('sevent_1', 'credential.changed', 'user_1', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let fx = Fixture::new();
        fx.service(&pool).delete("user_1", DeletedBy::SelfService).await.unwrap();

        assert!(!user_exists(&pool, "user_1").await);
        for (table, id) in [
            ("messaging_identities", "identity_1"),
            ("account", "account_1"),
            ("session", "session_1"),
            ("passkey", "passkey_1"),
        ] {
            let gone: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT NOT EXISTS (SELECT 1 FROM \"{table}\" WHERE id = $1)"
            )))
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(gone, "{table} row should be gone");
        }
        let vault_gone: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM space_keys WHERE id = 'vkey_1')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(vault_gone, "the vault key is shredded by trigger");
        // Events stay.
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM security_events WHERE id = $1)", "sevent_1").await);
        // The calendar connection is marked by the
        // departure trigger, with its job queued when
        // the queue schema is present.
        let (disconnecting, queued): (bool, bool) = sqlx::query_as(
            r#"SELECT disconnecting,
                      EXISTS (SELECT 1 FROM rakazo_jobs WHERE task = 'meeting.calendar-sync'
                              AND key = 'meeting-calendar:disconnect:conn_1')
               FROM meeting_calendar_connections WHERE id = 'conn_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(disconnecting, "the trigger marks the connection disconnecting");
        let ns: bool = sqlx::query_scalar(
            "SELECT to_regnamespace('graphile_worker') IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if ns {
            assert!(queued, "the disconnect job is queued");
        }
    })
    .await;
}

// Case 9: someone joins a claimed space while its
// bots go — the space stays, unclaimed after.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn joins_during_teardown_released() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_9").await;
        seed_own_org(&pool, "org_1", "space_1", "user_1").await;
        seed_bot(&pool, "bot_1", "space_1", "user_1").await;
        seed_computer(&pool, "computer_1", "space_1", "user_1", "dedicated", "bot:bot_1", Some("ref_1")).await;
        sqlx::query("UPDATE bots SET \"computerId\" = 'computer_1' WHERE id = 'bot_1'")
            .execute(&pool)
            .await
            .unwrap();

        let fx = Fixture::new();
        let hook_pool = pool.clone();
        fx.supervisor.set_hook(move |_call| {
            let pool = hook_pool.clone();
            Box::pin(async move {
                sqlx::query(
                    r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
                       VALUES ('mem-org_1-user_9', 'org_1', 'user_9', 'member', now())
                       ON CONFLICT DO NOTHING"#,
                )
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
                       VALUES ('sm-space_1-user_9', 'space_1', 'org_1', 'user_9', 'member', now())
                       ON CONFLICT DO NOTHING"#,
                )
                .execute(&pool)
                .await
                .unwrap();
            })
        });
        fx.service(&pool).delete("user_1", DeletedBy::SelfService).await.unwrap();
        assert!(!user_exists(&pool, "user_1").await);
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM spaces WHERE id = $1)", "space_1").await);
        let (claim, _, _) = space_claim(&pool, "space_1").await;
        assert_eq!(claim, None, "given up, not deleted");
        let joined: bool = sqlx::query_scalar(
            r#"SELECT EXISTS(SELECT 1 FROM space_members WHERE "spaceId" = 'space_1' AND "userId" = 'user_9')"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(joined);
    })
    .await;
}

// Case 10: another deletion's fresh claim on a space
// refuses (409, earlier claims given back); once it
// lapses the space is taken over.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn fresh_claim_blocks_stale_taken_over() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_org(&pool, "org_1").await;
        seed_member(&pool, "org_1", "user_1", "owner").await;
        seed_space(&pool, "space_free", "org_1", true).await;
        seed_space_member(&pool, "space_free", "org_1", "user_1", "owner").await;
        seed_space(&pool, "space_held", "org_1", false).await;
        seed_space_member(&pool, "space_held", "org_1", "user_1", "owner").await;
        sqlx::query(
            r#"UPDATE spaces SET "deletingAt" = clock_timestamp() - interval '1 minute',
               "deletionClaimId" = 'account-deletion:user_2',
               "deletionAttemptId" = 'attempt_2'
               WHERE id = 'space_held'"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let fx = Fixture::new();
        let refused = fx.service(&pool).delete_content("user_1").await;
        assert!(matches!(refused, Err(DeleteAccountFailure::InProgress)), "{refused:?}");
        let (claim, _, _) = space_claim(&pool, "space_free").await;
        assert_eq!(claim, None, "the earlier claim was given back");

        sqlx::query(
            r#"UPDATE spaces SET "deletingAt" = clock_timestamp() - interval '6 minutes'
               WHERE id = 'space_held'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        fx.service(&pool).delete("user_1", DeletedBy::SelfService).await.unwrap();
        assert!(!exists(&pool, "SELECT EXISTS(SELECT 1 FROM spaces WHERE id = $1)", "space_held").await);
    })
    .await;
}

// Case 11: two calls at once — one works, the other
// is refused; the claim stays fresh while the first
// works (renewal), so a third claim is refused too.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn concurrent_attempts() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_own_org(&pool, "org_1", "space_1", "user_1").await;
        seed_bot(&pool, "bot_1", "space_1", "user_1").await;
        seed_computer(&pool, "computer_1", "space_1", "user_1", "dedicated", "bot:bot_1", Some("ref_1")).await;
        sqlx::query("UPDATE bots SET \"computerId\" = 'computer_1' WHERE id = 'bot_1'")
            .execute(&pool)
            .await
            .unwrap();

        let fx = Fixture::new();
        fx.supervisor.block_first.store(true, Ordering::SeqCst);
        let pool_static: &'static PgPool = Box::leak(Box::new(pool.clone()));
        let sup = fx.supervisor.clone();
        let cal = fx.calendars.clone();
        let bil = fx.billing.clone();
        let fil = fx.files.clone();
        let first = tokio::spawn(async move {
            let svc = AccountDeletion::new(AccountDeletionDeps {
                pool: pool_static,
                supervisor: &*sup,
                data_dir: None,
                calendars: &*cal,
                billing: Some(&*bil),
                files: &*fil,
            });
            svc.delete_content("user_1").await
        });
        fx.supervisor.entered.notified().await;

        let second = fx.service(&pool).delete_content("user_1").await;
        assert!(matches!(second, Err(DeleteAccountFailure::InProgress)), "{second:?}");

        // The claim ages past five minutes; renewal
        // (driven directly here, the tick itself is
        // MTG-1's) makes it fresh again.
        sqlx::query(
            r#"UPDATE spaces SET "deletingAt" = clock_timestamp() - interval '6 minutes'
               WHERE "deletionClaimId" = 'account-deletion:user_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let (claim_id, attempt_id): (String, String) = sqlx::query_as(
            r#"SELECT "deletionClaimId", "deletionAttemptId" FROM spaces WHERE id = 'space_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let claims = rakazo_db::account_deletion::Claims {
            claim_id: claim_id.clone(),
            attempt_id,
            spaces: vec!["space_1".to_owned()],
            taken_over: vec![],
        };
        assert!(rakazo_db::account_deletion::renew_claims(&pool, &claims, &[]).await.unwrap());
        let third = rakazo_db::account_deletion::claim_leaving(&pool, "user_1").await;
        assert!(
            matches!(third, Err(rakazo_db::account_deletion::AccountDeletionError::InProgress)),
            "{third:?}"
        );

        fx.supervisor.release.notify_waiters();
        let first_result = tokio::time::timeout(Duration::from_secs(60), first)
            .await
            .expect("first attempt timed out")
            .unwrap();
        assert!(first_result.is_ok(), "{first_result:?}");
        assert!(!exists(&pool, "SELECT EXISTS(SELECT 1 FROM spaces WHERE id = $1)", "space_1").await);
    })
    .await;
}

// Case 12: the lease row is replaced while the bots
// go — no space is deleted afterwards and the claims
// are not touched (F4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn lease_replaced_mid_teardown() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_own_org(&pool, "org_1", "space_1", "user_1").await;
        seed_bot(&pool, "bot_1", "space_1", "user_1").await;
        seed_computer(&pool, "computer_1", "space_1", "user_1", "dedicated", "bot:bot_1", Some("ref_1")).await;
        sqlx::query("UPDATE bots SET \"computerId\" = 'computer_1' WHERE id = 'bot_1'")
            .execute(&pool)
            .await
            .unwrap();

        let fx = Fixture::new();
        let hook_pool = pool.clone();
        fx.supervisor.set_hook(move |_call| {
            let pool = hook_pool.clone();
            Box::pin(async move {
                sqlx::query(
                    r#"UPDATE leases SET fence = fence + 1
                       WHERE "key" = 'account-deletion:user_1'"#,
                )
                .execute(&pool)
                .await
                .unwrap();
            })
        });
        let result = fx.service(&pool).delete_content("user_1").await;
        assert!(result.is_err(), "{result:?}");
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM spaces WHERE id = $1)", "space_1").await);
        let (claim, _attempt, expired) = space_claim(&pool, "space_1").await;
        assert_eq!(claim.as_deref(), Some("account-deletion:user_1"), "claims untouched");
        assert!(!expired, "not expired by the failed attempt");
    })
    .await;
}

// Case 13: the old team home cannot be saved — error,
// and the repeat does it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn legacy_team_home() {
    use std::os::unix::fs::PermissionsExt;
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_2").await;
        seed_own_org(&pool, "org_own", "space_own", "user_1").await;
        seed_org(&pool, "org_stay").await;
        seed_member(&pool, "org_stay", "user_2", "owner").await;
        seed_member(&pool, "org_stay", "user_1", "member").await;
        seed_space(&pool, "space_stay", "org_stay", true).await;
        seed_space_member(&pool, "space_stay", "org_stay", "user_2", "owner").await;
        seed_space_member(&pool, "space_stay", "org_stay", "user_1", "member").await;
        sqlx::query(
            r#"INSERT INTO computers (id, "spaceId", "userId", kind, scope, "scopeKey", "homeKey", "createdAt", "updatedAt")
               VALUES ('computer_legacy', 'space_stay', 'user_2', 'boat', 'team', 'space_stay', 'team-space_stay', now(), now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO bot_deletions (id, "spaceId", name, "deletedByUserId", "memoriesPreserved")
               VALUES ('bot_dead_1', 'space_stay', 'Old Bot', 'user_1', false)"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let data_dir = std::env::temp_dir().join(format!(
            "acct-del-legacy-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let profile = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(b"bot_dead_1");
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            format!("chromium-bot-{}", &hex[..32])
        };
        let bots_dir = data_dir.join("homes/team-space_stay/bots/bot_dead_1");
        let profiles_dir = data_dir.join("homes/team-space_stay/.browser-profiles").join(&profile);
        std::fs::create_dir_all(&bots_dir).unwrap();
        std::fs::write(bots_dir.join("state.txt"), "x").unwrap();
        std::fs::create_dir_all(&profiles_dir).unwrap();
        std::fs::write(profiles_dir.join("prefs"), "x").unwrap();

        let fx = Fixture::new();
        let svc = AccountDeletion::new(AccountDeletionDeps {
            pool: &pool,
            supervisor: &*fx.supervisor,
            data_dir: Some(&data_dir),
            calendars: &*fx.calendars,
            billing: Some(&*fx.billing),
            files: &*fx.files,
        });
        // The bots directory is read-only: the folder
        // cannot be removed.
        let bots_parent = data_dir.join("homes/team-space_stay/bots");
        std::fs::set_permissions(&bots_parent, std::fs::Permissions::from_mode(0o500)).unwrap();
        let failed = svc.delete_content("user_1").await;
        assert!(matches!(failed, Err(DeleteAccountFailure::Failed(_))), "{failed:?}");
        assert!(bots_dir.exists());
        std::fs::set_permissions(&bots_parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        svc.delete_content("user_1").await.unwrap();
        assert!(!bots_dir.exists(), "bot folder removed");
        assert!(!profiles_dir.exists(), "browser profile removed");
        let _ = std::fs::remove_dir_all(&data_dir);
    })
    .await;
}

// Case 19: a stop between the content and the
// identity — the next call finishes it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn stopped_between_content_and_finish() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_own_org(&pool, "org_1", "space_1", "user_1").await;
        seed_bot(&pool, "bot_1", "space_1", "user_1").await;
        let fx = Fixture::new();
        fx.service(&pool).delete_content("user_1").await.unwrap();
        assert!(!exists(&pool, "SELECT EXISTS(SELECT 1 FROM spaces WHERE id = $1)", "space_1").await);
        assert!(user_exists(&pool, "user_1").await, "the identity is still there");
        fx.service(&pool).delete("user_1", DeletedBy::SelfService).await.unwrap();
        assert!(!user_exists(&pool, "user_1").await);
    })
    .await;
}

// Case 20: a stored file that is already gone counts
// as removed.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn missing_file_counts_removed() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_2").await;
        seed_own_org(&pool, "org_own", "space_own", "user_1").await;
        seed_org(&pool, "org_stay").await;
        seed_member(&pool, "org_stay", "user_2", "owner").await;
        seed_member(&pool, "org_stay", "user_1", "member").await;
        seed_space(&pool, "space_stay", "org_stay", true).await;
        seed_space_member(&pool, "space_stay", "org_stay", "user_2", "owner").await;
        seed_space_member(&pool, "space_stay", "org_stay", "user_1", "member").await;
        sqlx::query(
            r#"INSERT INTO artifacts (id, "spaceId", "userId", "memberUserId", name, "mimeType", size, hash, "storageKey", "createdAt")
               VALUES ('artifact_gone', 'space_stay', 'user_1', 'user_1', 'gone.txt', 'text/plain', 1, 'h', 'never_written_key', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let root = std::env::temp_dir().join(format!(
            "acct-del-files-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let fx = Fixture::new();
        let files = rakazo_api::account_deletion::LocalFiles(
            rakazo_api::artifact_storage::LocalArtifactStorage::new(root.clone()),
        );
        let svc = AccountDeletion::new(AccountDeletionDeps {
            pool: &pool,
            supervisor: &*fx.supervisor,
            data_dir: None,
            calendars: &*fx.calendars,
            billing: Some(&*fx.billing),
            files: &files,
        });
        svc.delete("user_1", DeletedBy::SelfService).await.unwrap();
        assert!(!exists(&pool, "SELECT EXISTS(SELECT 1 FROM artifacts WHERE id = $1)", "artifact_gone").await);
        let _ = std::fs::remove_dir_all(&root);
    })
    .await;
}

/// Tables with a user column that no cascade or
/// set-null chain from `"user"` reaches (step 6):
/// their rows stay, on purpose or by the cascade
/// rules, and each reason is recorded here.
const NOT_REACHED: &[(&str, &str)] = &[
    (
        "billing_audit_events",
        "append-only billing audit trail; kept on purpose",
    ),
    (
        "cloud_agents",
        "no foreign keys; rows stay (space deletion does not sweep them either)",
    ),
    (
        "meeting_calendar_connections",
        "no foreign key; marked disconnecting by the departure trigger, removed by MTG-8",
    ),
    (
        "messaging_link_codes",
        "no foreign key; short-lived codes swept by expiry",
    ),
    (
        "model_credit_entries",
        "ledger under the credit account: removed with the account when the organization goes, kept in staying organizations",
    ),
    (
        "rakazo_runs",
        "run journal: swept with claimed spaces, kept in staying spaces",
    ),
    (
        "security_events",
        "security event log; kept on purpose",
    ),
    (
        "speech_costs",
        "metering history attached to the organization; kept",
    ),
    (
        "usage_records",
        "metering history attached to the organization; kept",
    ),
];

/// Step 6: every public table with a userId, user_id,
/// memberUserId or createdByUserId column is reached
/// from `"user"` by a cascade or set-null foreign-key
/// chain, or is listed in NOT_REACHED. A table joining
/// the schema without either fails here.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn not_reached_inventory() {
    with_database(|pool| async move {
        let user_columns: Vec<String> = sqlx::query_scalar(
            r#"SELECT DISTINCT table_name FROM information_schema.columns
               WHERE table_schema = 'public'
                 AND column_name IN ('userId', 'user_id', 'memberUserId', 'createdByUserId')"#,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let edges: Vec<(String, String, String)> = sqlx::query_as(
            r#"SELECT tc.table_name, ccu.table_name, rc.delete_rule
               FROM information_schema.table_constraints tc
               JOIN information_schema.key_column_usage kcu
                 ON tc.constraint_name = kcu.constraint_name
                AND tc.table_schema = kcu.table_schema
               JOIN information_schema.constraint_column_usage ccu
                 ON tc.constraint_name = ccu.constraint_name
                AND tc.table_schema = ccu.table_schema
               JOIN information_schema.referential_constraints rc
                 ON tc.constraint_name = rc.constraint_name
               WHERE tc.constraint_type = 'FOREIGN KEY' AND tc.table_schema = 'public'"#,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        // Tables whose deletion follows the user row:
        // a cascade or set-null edge into a reached
        // table, transitively from "user".
        let mut reached: HashSet<String> = HashSet::from(["user".to_owned()]);
        loop {
            let mut grew = false;
            for (table, target, rule) in &edges {
                if (rule == "CASCADE" || rule == "SET NULL")
                    && reached.contains(target)
                    && reached.insert(table.clone())
                {
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        let listed: HashSet<&str> = NOT_REACHED.iter().map(|(table, _)| *table).collect();
        let mut unreached: Vec<&str> = user_columns
            .iter()
            .filter(|table| *table != "user" && !reached.contains(table.as_str()))
            .map(String::as_str)
            .collect();
        unreached.sort_unstable();
        let mut listed_sorted: Vec<&str> = listed.into_iter().collect();
        listed_sorted.sort_unstable();
        assert_eq!(
            unreached, listed_sorted,
            "user-column tables no cascade from \"user\" reaches"
        );
        for (_, reason) in NOT_REACHED {
            assert!(!reason.is_empty());
        }
    })
    .await;
}

// Case 18: the operator command — usage forms, the
// preview without --confirm, and the confirmed
// deletion (K1–K5).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn admin_command() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_own_org(&pool, "org_1", "space_1", "user_1").await;
        seed_bot(&pool, "bot_1", "space_1", "user_1").await;

        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(
            rakazo_api::admin::args::parse(&argv(&["account", "delete", "user_1@example.test"])),
            Some(rakazo_api::admin::args::Invocation {
                command: rakazo_api::admin::args::Command::AccountDelete {
                    email: "user_1@example.test".to_owned(),
                    confirm: false,
                },
                json: false,
            })
        );
        assert_eq!(
            rakazo_api::admin::args::parse(&argv(&[
                "account", "delete", "user_1@example.test", "--confirm"
            ])),
            Some(rakazo_api::admin::args::Invocation {
                command: rakazo_api::admin::args::Command::AccountDelete {
                    email: "user_1@example.test".to_owned(),
                    confirm: true,
                },
                json: false,
            })
        );
        // An id is not an address here; missing and
        // extra words are usage errors.
        assert_eq!(
            rakazo_api::admin::args::parse(&argv(&["account", "delete", "user_1"])),
            None
        );
        assert_eq!(rakazo_api::admin::args::parse(&argv(&["account", "delete"])), None);
        assert_eq!(
            rakazo_api::admin::args::parse(&argv(&[
                "account", "delete", "user_1@example.test", "extra"
            ])),
            None
        );

        let ctx = rakazo_api::admin::AdminContext {
            pool: pool.clone(),
            database_url: String::new(),
            encryption_key: None,
            inbound_origin: None,
            api_url: None,
            billing_provider: None,
        };
        // Preview: names the command, changes nothing.
        let preview = rakazo_api::admin::account_delete::run(&ctx, "user_1@example.test", false)
            .await
            .ok()
            .expect("preview succeeds");
        assert_eq!(
            preview.result.text,
            "Add --confirm to permanently delete the account for user_1@example.test (user_1)."
        );
        assert_eq!(preview.result.json["deleted"], false);
        assert!(user_exists(&pool, "user_1").await);
        assert!(exists(&pool, "SELECT EXISTS(SELECT 1 FROM bots WHERE id = $1)", "bot_1").await);

        // Confirmed: deleted, with both events recorded.
        let done = rakazo_api::admin::account_delete::run(&ctx, "user_1@example.test", true)
            .await
            .ok()
            .expect("confirmed deletion succeeds");
        assert_eq!(done.result.text, "Account deleted.");
        assert_eq!(done.result.json["deleted"], true);
        assert!(!user_exists(&pool, "user_1").await);
        for kind in ["auth.account.delete_requested", "auth.account.deleted"] {
            let seen: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM security_events WHERE type = $1 AND \"userId\" = 'user_1')",
            )
            .bind(kind)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(seen, "{kind} recorded");
        }
    })
    .await;
}
