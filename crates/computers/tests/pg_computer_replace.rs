//! TOOL-27 save/stop/replace over PostgreSQL: checkpoint
//! skips and limits, checkpoint-and-stop outcomes, and
//! the replace claim/teardown/settle flow. All
//! `#[ignore]`d: run with `TEST_DATABASE_URL` set and
//! `--ignored --test-threads=1`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use rakazo_adapters::computers::{PortableFile, SandboxError, SandboxProvider};
use rakazo_adapters::types::AbortController;
use rakazo_computers::home::{HomeStore, LocalHomeStore};
use rakazo_computers::provider_core::ProviderCore;
use rakazo_computers::replace::{ReplaceError, ReplaceMode, replace};
use rakazo_computers::router::RoutedProvider;
use rakazo_computers::save::{SaveError, checkpoint};
use rakazo_computers::start::{AllowAllLimits, ComputerDeps, ControlHolder, StartContext};
use rakazo_computers::stop::checkpoint_and_stop;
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
    let home_root = std::env::temp_dir().join(format!("rakazo-replace-test-{tag}-{run}"));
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

/// Create the fake provider's box for this home and point
/// the row at it, so provider calls resolve.
async fn seed_box(pool: &PgPool, stub: &StubProvider, fx: &Fixture) -> String {
    let reference = stub
        .provision(
            rakazo_adapters::computers::ProvisionRequest {
                bot_id: fx.home_key.clone(),
                ..Default::default()
            },
            &rakazo_adapters::types::AdapterContext::new("seed", "s", "u"),
        )
        .await
        .unwrap();
    sqlx::query(r#"UPDATE computers SET "providerRef" = $1 WHERE id = $2"#)
        .bind(&reference.provider_ref)
        .bind(&fx.computer)
        .execute(pool)
        .await
        .unwrap();
    stub.clear_calls();
    reference.provider_ref
}

async fn row(pool: &PgPool, fx: &Fixture) -> ComputerRow {
    computer_row(pool, &fx.computer)
        .await
        .unwrap()
        .expect("row")
}

fn script_export(stub: &StubProvider, files: Vec<PortableFile>) {
    stub.export_script
        .lock()
        .expect("export script lock")
        .push_back(Ok(files));
}

fn any_file_under(root: &Path, name: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        (path.is_dir() && any_file_under(&path, name))
            || path.file_name().is_some_and(|f| f == name)
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn checkpoint_saves_and_records_revision() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "save", "running", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        seed_box(&pool, &stub, &fx).await;
        script_export(
            &stub,
            vec![PortableFile {
                path: "notes/a.txt".to_owned(),
                content: b"hello".to_vec(),
                executable: false,
            }],
        );
        let deps = deps(&pool, &fx, stub.clone());
        let current = row(&pool, &fx).await;
        let saved = checkpoint(&deps, &current, &current.computer_ref(), &cx("op", &fx.bot))
            .await
            .unwrap();
        let revision = saved.expect("a save happened");
        assert_ne!(revision, "rev1");
        let after = row(&pool, &fx).await;
        assert_eq!(after.home_revision, revision);
        assert!(
            any_file_under(&fx.home_root, "a.txt"),
            "exported file stored"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn checkpoint_skips_booting_and_restore_pending() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "skipb", "booting", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        seed_box(&pool, &stub, &fx).await;
        script_export(
            &stub,
            vec![PortableFile {
                path: "a.txt".to_owned(),
                content: b"x".to_vec(),
                executable: false,
            }],
        );
        let deps = deps(&pool, &fx, stub.clone());
        let current = row(&pool, &fx).await;
        let saved = checkpoint(&deps, &current, &current.computer_ref(), &cx("op", &fx.bot))
            .await
            .unwrap();
        assert_eq!(saved, None, "a booting machine saves nothing");

        let fx2 = seed(&pool, "skipr", "running", Utc::now()).await;
        sqlx::query(r#"UPDATE computers SET "restorePending" = true WHERE id = $1"#)
            .bind(&fx2.computer)
            .execute(&pool)
            .await
            .unwrap();
        seed_box(&pool, &stub, &fx2).await;
        script_export(
            &stub,
            vec![PortableFile {
                path: "a.txt".to_owned(),
                content: b"x".to_vec(),
                executable: false,
            }],
        );
        let current2 = row(&pool, &fx2).await;
        let saved2 = checkpoint(
            &deps,
            &current2,
            &current2.computer_ref(),
            &cx("op2", &fx2.bot),
        )
        .await
        .unwrap();
        assert_eq!(saved2, None, "a restore-pending machine saves nothing");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn checkpoint_enforces_file_and_byte_limits() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "limit", "running", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        seed_box(&pool, &stub, &fx).await;
        let provider = Arc::new(RoutedProvider::from(ProviderCore::Stub(stub.clone())));
        let file = |path: &str, size: usize| PortableFile {
            path: path.to_owned(),
            content: vec![b'x'; size],
            executable: false,
        };

        let home: Arc<dyn HomeStore> = Arc::new(LocalHomeStore::with_limits(
            fx.home_root.clone(),
            rakazo_computers::WorkspaceExportLimits {
                max_bytes: 1 << 20,
                max_files: 1,
            },
        ));
        let deps = deps_with_home(&pool, provider.clone(), home);
        script_export(&stub, vec![file("a.txt", 4), file("b.txt", 4)]);
        let current = row(&pool, &fx).await;
        let err = checkpoint(&deps, &current, &current.computer_ref(), &cx("op", &fx.bot))
            .await
            .unwrap_err();
        assert!(
            matches!(err, SaveError::TooLargeFiles),
            "two files over a one-file limit: {err:?}"
        );

        let home: Arc<dyn HomeStore> = Arc::new(LocalHomeStore::with_limits(
            fx.home_root.clone(),
            rakazo_computers::WorkspaceExportLimits {
                max_bytes: 8,
                max_files: 100,
            },
        ));
        let deps = deps_with_home(&pool, provider, home);
        script_export(&stub, vec![file("big.txt", 64)]);
        let err = checkpoint(&deps, &current, &current.computer_ref(), &cx("op", &fx.bot))
            .await
            .unwrap_err();
        assert!(
            matches!(err, SaveError::TooLargeBytes),
            "64 bytes over an eight-byte limit: {err:?}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn checkpoint_and_stop_damaged_stops_discarding() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "dmg", "running", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        let seeded = seed_box(&pool, &stub, &fx).await;
        stub.export_script
            .lock()
            .expect("export script lock")
            .push_back(Err(SandboxError::Damaged));
        let deps = deps(&pool, &fx, stub.clone());
        let current = row(&pool, &fx).await;
        checkpoint_and_stop(&deps, &current, &current.computer_ref(), &cx("op", &fx.bot))
            .await
            .unwrap();
        let calls = stub.recorded();
        assert!(
            calls.contains(&format!("stop:{seeded}:true")),
            "a damaged machine stops discarding its unreadable files: {calls:?}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn checkpoint_and_stop_save_failure_never_stops() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "savefail", "running", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        seed_box(&pool, &stub, &fx).await;
        stub.export_script
            .lock()
            .expect("export script lock")
            .push_back(Err(SandboxError::Other("boom".to_owned())));
        let deps = deps(&pool, &fx, stub.clone());
        let current = row(&pool, &fx).await;
        let err = checkpoint_and_stop(&deps, &current, &current.computer_ref(), &cx("op", &fx.bot))
            .await
            .unwrap_err();
        assert!(
            matches!(err, rakazo_computers::stop::StopError::Save(_)),
            "the save error surfaces: {err:?}"
        );
        let calls = stub.recorded();
        assert!(
            !calls.iter().any(|c| c.starts_with("stop:")),
            "nothing stopped after a failed save: {calls:?}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn replace_reset_destroys_and_restarts() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "reset", "running", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        let seeded = seed_box(&pool, &stub, &fx).await;
        let deps = Arc::new(deps(&pool, &fx, stub.clone()));
        let started = replace(
            &deps,
            &fx.computer,
            ReplaceMode::Reset,
            &cx("op-reset", &fx.bot),
            ControlHolder::None,
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            started.provider_ref,
            row(&pool, &fx).await.provider_ref.expect("started ref"),
            "the started machine is the row's machine"
        );
        let calls = stub.recorded();
        assert!(
            calls.contains(&format!("destroy:{seeded}:false")),
            "the old machine was destroyed keeping its readable home: {calls:?}"
        );
        let after = row(&pool, &fx).await;
        assert_eq!(after.state, "running");
        assert_eq!(after.maintenance_id, None, "the claim settled away");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn replace_recover_saves_then_restarts() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "recover", "running", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        seed_box(&pool, &stub, &fx).await;
        script_export(
            &stub,
            vec![PortableFile {
                path: "keep.txt".to_owned(),
                content: b"kept".to_vec(),
                executable: false,
            }],
        );
        let deps = Arc::new(deps(&pool, &fx, stub.clone()));
        replace(
            &deps,
            &fx.computer,
            ReplaceMode::Recover,
            &cx("op-recover", &fx.bot),
            ControlHolder::None,
            None,
            false,
        )
        .await
        .unwrap();
        let after = row(&pool, &fx).await;
        assert_eq!(after.state, "running");
        assert_ne!(
            after.home_revision.as_str(),
            "rev1",
            "the pre-replace save recorded a revision"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn replace_recover_skips_pre_export_save_failure() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "recskip", "running", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        let seeded = seed_box(&pool, &stub, &fx).await;
        stub.export_script
            .lock()
            .expect("export script lock")
            .push_back(Err(SandboxError::Other("boom".to_owned())));
        let deps = Arc::new(deps(&pool, &fx, stub.clone()));
        replace(
            &deps,
            &fx.computer,
            ReplaceMode::Recover,
            &cx("op-skip", &fx.bot),
            ControlHolder::None,
            None,
            false,
        )
        .await
        .unwrap();
        let calls = stub.recorded();
        assert!(
            calls.contains(&format!("destroy:{seeded}:true")),
            "recover destroys discarding the unread home: {calls:?}"
        );
        assert_eq!(row(&pool, &fx).await.state, "running");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn replace_update_save_failure_restores_running() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "updfail", "running", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        seed_box(&pool, &stub, &fx).await;
        stub.export_script
            .lock()
            .expect("export script lock")
            .push_back(Err(SandboxError::Other("boom".to_owned())));
        let deps = Arc::new(deps(&pool, &fx, stub.clone()));
        let err = replace(
            &deps,
            &fx.computer,
            ReplaceMode::Update {
                update_id: "upd-1".to_owned(),
            },
            &cx("op-update", &fx.bot),
            ControlHolder::None,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, ReplaceError::Save(_)),
            "an update never proceeds past a failed save: {err:?}"
        );
        let after = row(&pool, &fx).await;
        assert_eq!(after.state, "running", "the untouched machine is back");
        assert_eq!(after.maintenance_id, None);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn replace_foreign_execution_lease_is_busy() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lease", "running", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        seed_box(&pool, &stub, &fx).await;
        sqlx::query(
            r#"INSERT INTO computer_execution_leases (id, "computerId", "botId", "runId", fence, "expiresAt", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, 1, now() + interval '1 hour', now(), now())"#,
        )
        .bind(format!("lease_{}", nonce()))
        .bind(&fx.computer)
        .bind(format!("bot_other_{}", nonce()))
        .bind(format!("run_other_{}", nonce()))
        .execute(&pool)
        .await
        .unwrap();
        let deps = Arc::new(deps(&pool, &fx, stub.clone()));
        let err = replace(
            &deps,
            &fx.computer,
            ReplaceMode::Reset,
            &cx("op-lease", &fx.bot),
            ControlHolder::None,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, ReplaceError::Busy(_)),
            "another bot's live lease refuses the replace: {err:?}"
        );
        let after = row(&pool, &fx).await;
        assert_eq!(after.state, "running", "the row was left untouched");
        assert_eq!(after.maintenance_id, None);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn replace_hands_back_idle_takeover() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "handback", "running", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        let seeded = seed_box(&pool, &stub, &fx).await;
        sqlx::query(
            r#"UPDATE computers SET "controlHolder" = 'user', "controlUserId" = $1,
               "controlBotId" = $2, "controlLeaseId" = 'lease-hb',
               "controlLeaseExpiresAt" = now() + interval '1 hour'
               WHERE id = $3"#,
        )
        .bind(&fx.user)
        .bind(&fx.bot)
        .bind(&fx.computer)
        .execute(&pool)
        .await
        .unwrap();
        let deps = Arc::new(deps(&pool, &fx, stub.clone()));
        let mut context = cx("op-hb", &fx.bot);
        context.user_id = fx.user.clone();
        context.hand_back_idle_takeover = true;
        replace(
            &deps,
            &fx.computer,
            ReplaceMode::Reset,
            &context,
            ControlHolder::None,
            None,
            false,
        )
        .await
        .unwrap();
        let calls = stub.recorded();
        assert!(
            calls.contains(&format!("release_screen:{seeded}")),
            "the idle takeover was handed back first: {calls:?}"
        );
        let after = row(&pool, &fx).await;
        assert_eq!(after.state, "running");
        assert_ne!(after.control_holder, "user", "no person holds it now");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn replace_under_foreign_maintenance_is_busy() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "maint", "running", Utc::now()).await;
        let stub = Arc::new(StubProvider::new("fake"));
        seed_box(&pool, &stub, &fx).await;
        sqlx::query(r#"UPDATE computers SET "maintenanceId" = 'other-op' WHERE id = $1"#)
            .bind(&fx.computer)
            .execute(&pool)
            .await
            .unwrap();
        let deps = Arc::new(deps(&pool, &fx, stub.clone()));
        let err = replace(
            &deps,
            &fx.computer,
            ReplaceMode::Reset,
            &cx("op-mine", &fx.bot),
            ControlHolder::None,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, ReplaceError::Busy("maintenance")),
            "a maintenance claim by another operation refuses: {err:?}"
        );
        let after = row(&pool, &fx).await;
        assert_eq!(after.state, "running");
        assert_eq!(after.maintenance_id.as_deref(), Some("other-op"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn replace_quarantined_destroy_failure_restores_quarantine() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "quar", "quarantined", Utc::now()).await;
        let mut stub = StubProvider::new("fake");
        stub.destroy_error = Some(SandboxError::Other("boom".to_owned()));
        let stub = Arc::new(stub);
        seed_box(&pool, &stub, &fx).await;
        let deps = Arc::new(deps(&pool, &fx, stub.clone()));
        let err = replace(
            &deps,
            &fx.computer,
            ReplaceMode::Reset,
            &cx("op-quar", &fx.bot),
            ControlHolder::None,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, ReplaceError::Sandbox(_)),
            "the destroy failure surfaces: {err:?}"
        );
        let after = row(&pool, &fx).await;
        assert_eq!(after.state, "quarantined", "quarantine is restored");
        assert_eq!(after.maintenance_id, None);
    })
    .await;
}
