//! TOOL-15 computer starts over PostgreSQL: claims,
//! reclaim races, reuse, restore, damaged recovery,
//! rollback states. All `#[ignore]`d: run with
//! `TEST_DATABASE_URL` set and `--ignored --test-threads=1`.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;

use rakazo_adapters::computers::{ComputerRef, SandboxError, SandboxProvider};
use rakazo_adapters::types::{AbortController, BoxFuture};
use rakazo_computers::home::{HomeStore, LocalHomeStore};
use rakazo_computers::provider_core::ProviderCore;
use rakazo_computers::router::RoutedProvider;
use rakazo_computers::start::{
    AllowAllLimits, ComputerDeps, ControlHolder, StartContext, StartError, StartLimits, StartPlan,
    provision,
};
use rakazo_computers::stub_provider::StubProvider;
use rakazo_db::computer_rows::{ComputerRow, computer_row};
use rakazo_db::queue::PgJobQueue;

#[path = "../../../bins/api/src/pg_test_schema.rs"]
mod pg_test_schema;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

struct Fixture {
    #[allow(dead_code)]
    space: String,
    user: String,
    bot: String,
    computer: String,
    home_key: String,
    home_root: PathBuf,
}

async fn seed(pool: &PgPool, tag: &str, state: &str, updated_at: DateTime<Utc>) -> Fixture {
    let run = nonce();
    let org = format!("org_{tag}_{run}");
    let user = format!("user_{tag}_{run}");
    let space = format!("space_{tag}_{run}");
    let bot = format!("bot_{tag}_{run}");
    let thread = format!("thread_{tag}_{run}");
    let computer = format!("computer_{tag}_{run}");
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#,
    )
    .bind(&user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&space)
        .bind(&org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, state,
           "providerRef", "homeRevision", "updatedAt", "createdAt")
           VALUES ($1, $2, $3, 'dedicated', $4, $5, 'fake', $6, $7, 'rev1', $8, now())"#,
    )
    .bind(&computer)
    .bind(&space)
    .bind(&user)
    .bind(&bot)
    .bind(&bot)
    .bind(state)
    .bind(if state == "running" { Some("ref-old") } else { None })
    .bind(updated_at)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", "computerId", name, color, "conversationMode", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'B', 'blue', 'shared', now(), now())"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .bind(&computer)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&thread)
    .bind(&space)
    .bind(&user)
    .bind(&bot)
    .execute(pool)
    .await
    .unwrap();
    let home_root = std::env::temp_dir().join(format!("rakazo-start-test-{tag}-{run}"));
    std::fs::create_dir_all(&home_root).unwrap();
    Fixture {
        home_key: bot.clone(),
        space,
        user,
        bot,
        computer,
        home_root,
    }
}

fn deps(pool: &PgPool, fx: &Fixture, stub: Arc<StubProvider>) -> ComputerDeps {
    let provider = Arc::new(RoutedProvider::from(ProviderCore::Stub(stub)));
    let home: Arc<dyn HomeStore> = Arc::new(LocalHomeStore::new(fx.home_root.clone()));
    deps_with_home(pool, provider, home)
}

fn deps_with_home(
    pool: &PgPool,
    provider: Arc<RoutedProvider>,
    home: Arc<dyn HomeStore>,
) -> ComputerDeps {
    ComputerDeps {
        pool: pool.clone(),
        sandbox: provider,
        home,
        limits: Arc::new(AllowAllLimits),
        jobs: Arc::new(PgJobQueue::new(pool.clone())),
        ring: None,
    }
}

fn cx(operation: &str, bot: &str) -> StartContext {
    StartContext {
        operation_id: operation.to_owned(),
        user_id: String::new(),
        hand_back_idle_takeover: false,
        run: None,
        bot_id: Some(bot.to_owned()),
        lease: None,
        signal: AbortController::new().signal(),
    }
}

/// Create the fake provider's box for this home so every
/// scripted reference to it resolves in prepare/stop/destroy.
async fn seed_box(stub: &StubProvider, home_key: &str) -> String {
    let reference = stub
        .provision(
            rakazo_adapters::computers::ProvisionRequest {
                bot_id: home_key.to_owned(),
                ..Default::default()
            },
            &rakazo_adapters::types::AdapterContext::new("seed", "s", "u"),
        )
        .await
        .unwrap();
    reference.provider_ref
}

fn fresh_ref(provider_ref: &str) -> ComputerRef {
    ComputerRef {
        id: provider_ref.to_owned(),
        bot_id: "home".to_owned(),
        kind: "fake".to_owned(),
        provider_ref: provider_ref.to_owned(),
        fresh: Some(true),
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    }
}

async fn row(pool: &PgPool, fx: &Fixture) -> ComputerRow {
    computer_row(pool, &fx.computer)
        .await
        .unwrap()
        .expect("row")
}

struct UsedUpLimits;

impl StartLimits for UsedUpLimits {
    fn plan(&self, _computer_id: &str) -> BoxFuture<'_, Result<StartPlan, StartError>> {
        Box::pin(async {
            Ok(StartPlan {
                size: Some(rakazo_adapters::computers::ComputerSize::Standard),
                trial: false,
            })
        })
    }
    fn allowance_used_up<'a>(
        &'a self,
        _space_id: &'a str,
        _kind: &'a str,
        _own_connection: bool,
    ) -> BoxFuture<'a, Result<bool, StartError>> {
        Box::pin(async { Ok(true) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn two_starts_at_once_one_wins() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "race", "stopped", Utc::now()).await;
        let mut stub = StubProvider::new("fake");
        stub.provision_hook = Some(Arc::new(|| {
            std::thread::sleep(std::time::Duration::from_millis(300));
        }));
        let stub = Arc::new(stub);
        let deps = Arc::new(deps(&pool, &fx, stub.clone()));
        let run = |op: &'static str| {
            let deps = deps.clone();
            let fx_bot = fx.bot.clone();
            let fx_comp = fx.computer.clone();
            async move {
                provision(
                    &deps,
                    &fx_comp,
                    &cx(op, &fx_bot),
                    ControlHolder::None,
                    None,
                )
                .await
            }
        };
        let (first, second) = tokio::join!(run("op-a"), run("op-b"));
        let outcomes = [&first, &second];
        let oks = outcomes.iter().filter(|o| o.is_ok()).count();
        let busy = outcomes
            .iter()
            .filter(|o| matches!(o, Err(StartError::Busy(_))))
            .count();
        assert_eq!((oks, busy), (1, 1), "{first:?} {second:?}");
        assert_eq!(row(&pool, &fx).await.state, "running");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn young_boot_is_busy_without_waiting() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "young", "booting", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        let deps = deps(&pool, &fx, stub);
        let error = provision(
            &deps,
            &fx.computer,
            &cx("op-1", &fx.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, StartError::Busy("boot_in_progress")),
            "{error:?}"
        );
        assert_eq!(row(&pool, &fx).await.state, "booting");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn abandoned_boot_reclaims_once() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let old = Utc::now() - Duration::minutes(6);
        let fx = seed(&pool, "reclaim", "booting", old).await;
        let mut stub = StubProvider::new("fake");
        let box_ref = seed_box(&stub, &fx.home_key).await;
        stub.provision_script
            .lock()
            .unwrap()
            .push_back(Ok(fresh_ref(&box_ref)));
        stub.provision_hook = Some(Arc::new(|| {
            std::thread::sleep(std::time::Duration::from_millis(300));
        }));
        let stub = Arc::new(stub);
        let deps = Arc::new(deps(&pool, &fx, stub.clone()));
        let run = |op: &'static str| {
            let deps = deps.clone();
            let bot = fx.bot.clone();
            let comp = fx.computer.clone();
            async move { provision(&deps, &comp, &cx(op, &bot), ControlHolder::None, None).await }
        };
        let (first, second) = tokio::join!(run("op-a"), run("op-b"));
        let oks = [&first, &second].iter().filter(|o| o.is_ok()).count();
        assert_eq!(oks, 1, "{first:?} {second:?}");
        let stored = row(&pool, &fx).await;
        assert_eq!(stored.state, "running");
        assert_eq!(stored.provider_ref.as_deref(), Some(box_ref.as_str()));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn confirmed_running_machine_is_reused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "reuse", "running", Utc::now()).await;
        sqlx::query(
            r#"UPDATE computers SET "runningSince" = now() - interval '10 minutes',
               "screenGeneration" = 7 WHERE id = $1"#,
        )
        .bind(&fx.computer)
        .execute(&pool)
        .await
        .unwrap();
        let before = row(&pool, &fx).await;
        let mut stub = StubProvider::new("fake");
        stub.is_running_value = Some(Ok(true));
        let deps = deps(&pool, &fx, Arc::new(stub));
        let reference = provision(
            &deps,
            &fx.computer,
            &cx("op-1", &fx.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(reference.provider_ref, "ref-old");
        let after = row(&pool, &fx).await;
        assert_eq!(after.running_since, before.running_since);
        assert_eq!(after.screen_generation, 7);
        // No second run record for the same stretch.
        let runs: i64 =
            sqlx::query_scalar(r#"SELECT count(*) FROM computer_runs WHERE "computerId" = $1"#)
                .bind(&fx.computer)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(runs, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn fresh_machine_restores_the_saved_home() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fresh", "stopped", Utc::now()).await;
        let home = LocalHomeStore::new(fx.home_root.clone());
        home.write_file(&fx.home_key, "note.txt", b"saved words")
            .await
            .unwrap();
        let stub = StubProvider::new("fake");
        let box_ref = seed_box(&stub, &fx.home_key).await;
        stub.provision_script
            .lock()
            .unwrap()
            .push_back(Ok(fresh_ref(&box_ref)));
        let stub = Arc::new(stub);
        let deps = deps_with_home(
            &pool,
            Arc::new(RoutedProvider::from(ProviderCore::Stub(stub.clone()))),
            Arc::new(LocalHomeStore::new(fx.home_root.clone())),
        );
        let reference = provision(
            &deps,
            &fx.computer,
            &cx("op-1", &fx.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(reference.provider_ref, box_ref);
        assert!(
            stub.recorded()
                .iter()
                .any(|call| call.starts_with("import:")),
            "{:?}",
            stub.recorded()
        );
        let stored = row(&pool, &fx).await;
        assert_eq!(stored.state, "running");
        assert!(!stored.restore_pending);
        // The running-time row opened at the stretch start.
        let runs: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM computer_runs WHERE "computerId" = $1 AND "endedAt" IS NULL"#,
        )
        .bind(&fx.computer)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(runs, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn damaged_once_recovers() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "dmg1", "stopped", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        let box_ref = seed_box(&stub, &fx.home_key).await;
        {
            let mut first = fresh_ref(&box_ref);
            first.fresh = Some(false);
            stub.provision_script.lock().unwrap().push_back(Ok(first));
        }
        stub.prepare_script
            .lock()
            .unwrap()
            .push_back(Err(SandboxError::Damaged));
        let deps = deps(&pool, &fx, stub.clone());
        let reference = provision(
            &deps,
            &fx.computer,
            &cx("op-1", &fx.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(reference.provider_ref, box_ref);
        let stored = row(&pool, &fx).await;
        assert_eq!(stored.state, "running");
        assert!(stored.auto_recovered_at.is_some());
        assert!(stub.recorded().iter().any(|c| c.starts_with("stop:")));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn damaged_twice_quarantines_and_releases_control() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "dmg2", "stopped", Utc::now()).await;
        sqlx::query(
            r#"UPDATE computers SET "controlHolder" = 'user', "controlLeaseId" = 'lease-1',
               "controlUserId" = $2, "controlLeaseExpiresAt" = now() + interval '1 minute',
               "controlBotId" = $3 WHERE id = $1"#,
        )
        .bind(&fx.computer)
        .bind(&fx.user)
        .bind(&fx.bot)
        .execute(&pool)
        .await
        .unwrap();
        let stub = Arc::new(StubProvider::new("fake"));
        let box_ref = seed_box(&stub, &fx.home_key).await;
        {
            let mut first = fresh_ref(&box_ref);
            first.fresh = Some(false);
            stub.provision_script.lock().unwrap().push_back(Ok(first));
        }
        {
            let mut prepare_script = stub.prepare_script.lock().unwrap();
            prepare_script.push_back(Err(SandboxError::Damaged));
            prepare_script.push_back(Err(SandboxError::Damaged));
        }
        let deps = deps(&pool, &fx, stub);
        let error = provision(
            &deps,
            &fx.computer,
            &cx("op-1", &fx.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, StartError::Sandbox(SandboxError::Damaged)),
            "{error:?}"
        );
        let stored = row(&pool, &fx).await;
        assert_eq!(stored.state, "quarantined");
        assert!(stored.restore_pending);
        assert_eq!(stored.control_holder, "none");
        assert!(stored.control_lease_id.is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn size_unavailable_retries_without_size() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "size", "stopped", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        let box_ref = seed_box(&stub, &fx.home_key).await;
        {
            let mut script = stub.provision_script.lock().unwrap();
            script.push_back(Err(SandboxError::SizeUnavailable("no large".to_owned())));
            script.push_back(Ok(fresh_ref(&box_ref)));
        }
        let deps = deps(&pool, &fx, stub);
        let reference = provision(
            &deps,
            &fx.computer,
            &cx("op-1", &fx.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(reference.provider_ref, box_ref);
        assert_eq!(row(&pool, &fx).await.state, "running");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn allowance_used_leaves_the_row_untouched() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "allow", "stopped", Utc::now()).await;
        let before = row(&pool, &fx).await;
        let stub = Arc::new(StubProvider::new("fake"));
        let mut deps = deps(&pool, &fx, stub);
        deps.limits = Arc::new(UsedUpLimits);
        let error = provision(
            &deps,
            &fx.computer,
            &cx("op-1", &fx.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, StartError::AllowanceUsed), "{error:?}");
        let after = row(&pool, &fx).await;
        assert_eq!(after.state, before.state);
        assert_eq!(after.updated_at, before.updated_at);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn maintenance_and_quarantine_refuse() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "maint", "stopped", Utc::now()).await;
        sqlx::query(r#"UPDATE computers SET "maintenanceId" = 'other-op' WHERE id = $1"#)
            .bind(&fx.computer)
            .execute(&pool)
            .await
            .unwrap();
        let stub = Arc::new(StubProvider::new("fake"));
        let first_deps = deps(&pool, &fx, stub);
        let error = provision(
            &first_deps,
            &fx.computer,
            &cx("op-1", &fx.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, StartError::Busy("maintenance")),
            "{error:?}"
        );

        let fx2 = seed(&pool, "quar", "quarantined", Utc::now()).await;
        let deps2 = deps(&pool, &fx2, Arc::new(StubProvider::new("fake")));
        let error = provision(
            &deps2,
            &fx2.computer,
            &cx("op-1", &fx2.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, StartError::RecoveryRequired), "{error:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn row_changed_mid_start_loses_activation() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lost", "stopped", Utc::now()).await;
        let mut stub = StubProvider::new("fake");
        let box_ref = seed_box(&stub, &fx.home_key).await;
        stub.provision_script
            .lock()
            .unwrap()
            .push_back(Ok(fresh_ref(&box_ref)));
        let pool2 = pool.clone();
        let computer2 = fx.computer.clone();
        stub.provision_hook = Some(Arc::new(move || {
            let pool = pool2.clone();
            let computer = computer2.clone();
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async move {
                    let _ = sqlx::query(
                        r#"UPDATE computers SET "updatedAt" = "updatedAt" + interval '1 second'
                           WHERE id = $1"#,
                    )
                    .bind(&computer)
                    .execute(&pool)
                    .await;
                });
            });
        }));
        let stub = Arc::new(stub);
        let deps = deps(&pool, &fx, stub.clone());
        let error = provision(
            &deps,
            &fx.computer,
            &cx("op-1", &fx.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(&error, StartError::Busy(_)), "{error:?}");
        // The winner's row stands; our machine was rolled back.
        assert_eq!(row(&pool, &fx).await.state, "booting");
        assert!(stub.recorded().iter().any(|c| c.starts_with("destroy:")));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn suspend_settling_lets_the_start_through() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "susp", "suspending", Utc::now()).await;
        let pool2 = pool.clone();
        let computer2 = fx.computer.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let _ = sqlx::query("UPDATE computers SET state = 'stopped' WHERE id = $1")
                .bind(&computer2)
                .execute(&pool2)
                .await;
        });
        let stub = Arc::new(StubProvider::new("fake"));
        let box_ref = seed_box(&stub, &fx.home_key).await;
        stub.provision_script
            .lock()
            .unwrap()
            .push_back(Ok(fresh_ref(&box_ref)));
        let deps = deps(&pool, &fx, stub);
        let reference = provision(
            &deps,
            &fx.computer,
            &cx("op-1", &fx.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(reference.provider_ref, box_ref);
        assert_eq!(row(&pool, &fx).await.state, "running");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn cancel_during_provision_rolls_back() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "cancel", "stopped", Utc::now()).await;
        let mut stub = StubProvider::new("fake");
        stub.provision_script
            .lock()
            .unwrap()
            .push_back(Ok(fresh_ref("ref-cancel")));
        let controller = AbortController::new();
        let aborter = controller.clone();
        stub.provision_hook = Some(Arc::new(move || aborter.abort()));
        let stub = Arc::new(stub);
        let deps = deps(&pool, &fx, stub.clone());
        let mut context = cx("op-1", &fx.bot);
        context.signal = controller.signal();
        let error = provision(&deps, &fx.computer, &context, ControlHolder::None, None)
            .await
            .unwrap_err();
        assert!(matches!(error, StartError::Cancelled), "{error:?}");
        // No row stays booting; the fresh machine was destroyed.
        assert_eq!(row(&pool, &fx).await.state, "error");
        assert!(stub.recorded().iter().any(|c| c.starts_with("destroy:")));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unconfirmed_rollback_keeps_the_machine_quarantined() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "keep", "stopped", Utc::now()).await;
        let mut stub = StubProvider::new("fake");
        stub.provision_script
            .lock()
            .unwrap()
            .push_back(Ok(fresh_ref("ref-kept")));
        stub.prepare_script
            .lock()
            .unwrap()
            .push_back(Err(SandboxError::Other("boom".to_owned())));
        stub.destroy_error = Some(SandboxError::UnsafeStop("cannot confirm".to_owned()));
        let deps = deps(&pool, &fx, Arc::new(stub));
        let error = provision(
            &deps,
            &fx.computer,
            &cx("op-1", &fx.bot),
            ControlHolder::None,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, StartError::Aggregate(_)), "{error:?}");
        let stored = row(&pool, &fx).await;
        assert_eq!(stored.state, "quarantined");
        assert_eq!(stored.provider_ref.as_deref(), Some("ref-kept"));
        assert!(stored.restore_pending);
    })
    .await;
}
