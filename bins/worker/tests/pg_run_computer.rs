//! TOOL-43 the computer of a run over PostgreSQL:
//! execution leases (waiting, fencing, yielding),
//! the lazy start, turn files, the end-of-turn save,
//! and letting go. All `#[ignore]`d: run with
//! `TEST_DATABASE_URL` set and
//! `--ignored --test-threads=1`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use sqlx::PgPool;

use rakazo_adapters::computers::{PortableFile, SandboxProvider};
use rakazo_adapters::types::{AbortController, AbortSignal, AdapterContext};
use rakazo_computers::home::{HomeStore, LocalHomeStore};
use rakazo_computers::leases::ExecutionLease;
use rakazo_computers::provider_core::ProviderCore;
use rakazo_computers::router::RoutedProvider;
use rakazo_computers::start::{AllowAllLimits, ComputerDeps};
use rakazo_computers::stub_provider::StubProvider;
use rakazo_contracts::threads_message_blocks::MessageBlock;
use rakazo_db::artifact_files::ArtifactFiles;
use rakazo_db::queue::PgJobQueue;
use rakazo_worker::run_computer::files::{FileBlockRef, MaterializedFile};
use rakazo_worker::run_computer::{RunComputer, RunComputerSpec, SaveReason};

#[path = "../../api/src/pg_test_schema.rs"]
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

struct Fx {
    space: String,
    user: String,
    bot1: String,
    bot2: String,
    thread1: String,
    thread2: String,
    team: String,
    dedicated: String,
    home_root: PathBuf,
    artifacts_root: PathBuf,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let org = format!("org_{tag}_{run}");
    let user = format!("user_{tag}_{run}");
    let space = format!("space_{tag}_{run}");
    let bot1 = format!("bot1_{tag}_{run}");
    let bot2 = format!("bot2_{tag}_{run}");
    let thread1 = format!("thread1_{tag}_{run}");
    let thread2 = format!("thread2_{tag}_{run}");
    let team = format!("computer_team_{tag}_{run}");
    let dedicated = format!("computer_ded_{tag}_{run}");
    let team_home = format!("team-{space}");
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
           "homeRevision", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'team', $4, $4, 'fake', 'stopped', 'rev1', now(), now())"#,
    )
    .bind(&team)
    .bind(&space)
    .bind(&user)
    .bind(&team_home)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, state,
           "homeRevision", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'dedicated', $4, $4, 'fake', 'stopped', 'rev1', now(), now())"#,
    )
    .bind(&dedicated)
    .bind(&space)
    .bind(&user)
    .bind(&bot1)
    .execute(pool)
    .await
    .unwrap();
    for (bot, thread) in [(&bot1, &thread1), (&bot2, &thread2)] {
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#,
        )
        .bind(bot)
        .bind(&space)
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#,
        )
        .bind(thread)
        .bind(&space)
        .bind(&user)
        .bind(bot)
        .execute(pool)
        .await
        .unwrap();
    }
    // Both bots share the team computer by default.
    sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id IN ($2, $3)"#)
        .bind(&team)
        .bind(&bot1)
        .bind(&bot2)
        .execute(pool)
        .await
        .unwrap();
    let home_root = std::env::temp_dir().join(format!("rakazo-runcomp-home-{tag}-{run}"));
    let artifacts_root = std::env::temp_dir().join(format!("rakazo-runcomp-artifacts-{tag}-{run}"));
    std::fs::create_dir_all(&home_root).unwrap();
    std::fs::create_dir_all(&artifacts_root).unwrap();
    Fx {
        space,
        user,
        bot1,
        bot2,
        thread1,
        thread2,
        team,
        dedicated,
        home_root,
        artifacts_root,
    }
}

async fn seed_run(
    pool: &PgPool,
    fx: &Fx,
    bot: &str,
    thread: &str,
    trigger: &str,
    worker: &str,
    fence: i32,
) -> String {
    let run_id = format!("run_{}", nonce());
    let task_id = format!("task_{run_id}");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "threadId", "botId", "userId", status, prompt, "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'running', 'fixture', now())"#,
    )
    .bind(&task_id)
    .bind(&fx.space)
    .bind(thread)
    .bind(bot)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
           "leaseOwner", "leaseFence", "leaseExpiresAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'running', $7, $8, $9, now() + interval '1 hour', now())"#,
    )
    .bind(&run_id)
    .bind(&fx.space)
    .bind(bot)
    .bind(thread)
    .bind(&task_id)
    .bind(&fx.user)
    .bind(trigger)
    .bind(worker)
    .bind(fence)
    .execute(pool)
    .await
    .unwrap();
    run_id
}

fn deps(pool: &PgPool, fx: &Fx, stub: Arc<StubProvider>) -> Arc<ComputerDeps> {
    let provider = Arc::new(RoutedProvider::from(ProviderCore::Stub(stub)));
    let home: Arc<dyn HomeStore> = Arc::new(LocalHomeStore::new(fx.home_root.clone()));
    Arc::new(ComputerDeps {
        pool: pool.clone(),
        sandbox: provider,
        home,
        limits: Arc::new(AllowAllLimits),
        jobs: Arc::new(PgJobQueue::new(pool.clone())),
        ring: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn computer(
    pool: &PgPool,
    fx: &Fx,
    stub: Arc<StubProvider>,
    run_id: &str,
    bot: &str,
    trigger: &str,
    worker: &str,
    fence: i32,
    signal: AbortSignal,
    current_turn: Vec<MessageBlock>,
    recent: Vec<MaterializedFile>,
    recent_blocks: Vec<FileBlockRef>,
) -> Arc<RunComputer> {
    let thread = if bot == fx.bot1 {
        fx.thread1.clone()
    } else {
        fx.thread2.clone()
    };
    Arc::new(RunComputer::new(RunComputerSpec {
        deps: deps(pool, fx, stub),
        artifacts: ArtifactFiles::new(fx.artifacts_root.clone()),
        run_id: run_id.to_owned(),
        bot_id: bot.to_owned(),
        user_id: fx.user.clone(),
        space_id: fx.space.clone(),
        thread_id: thread,
        source_message_id: None,
        worker_id: worker.to_owned(),
        fence,
        trigger: trigger.to_owned(),
        bot_owner_id: fx.user.clone(),
        non_owner_chat: false,
        browser_egress: None,
        signal,
        current_turn,
        recent,
        recent_blocks,
        lease_cell: Arc::new(std::sync::Mutex::new(None)),
        lease_paused: Arc::new(AtomicBool::new(false)),
    }))
}

/// A finished run settles: it stops reading as a
/// waiting person run (the dispatch settle does this).
async fn settle_run(pool: &PgPool, run_id: &str) {
    sqlx::query(r#"UPDATE runs SET status = 'completed' WHERE id = $1"#)
        .bind(run_id)
        .execute(pool)
        .await
        .unwrap();
}

async fn lease_row(pool: &PgPool, computer: &str, bot: &str) -> Option<(i64, bool)> {
    sqlx::query_as::<_, (i32, bool)>(
        r#"SELECT fence, "expiresAt" > now() FROM computer_execution_leases
           WHERE "computerId" = $1 AND "botId" = $2"#,
    )
    .bind(computer)
    .bind(bot)
    .fetch_optional(pool)
    .await
    .unwrap()
    .map(|(fence, live)| (i64::from(fence), live))
}

async fn seed_artifact(pool: &PgPool, fx: &Fx, bot: &str, name: &str, content: &[u8]) -> String {
    let artifact = format!("art_{}", nonce());
    let key = format!("key_{artifact}");
    ArtifactFiles::new(fx.artifacts_root.clone())
        .write_bytes(pool, None, &fx.space, &key, content)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO artifacts (id, "spaceId", "userId", "botId", name, "mimeType", size, hash, "storageKey", "createdAt")
           VALUES ($1, $2, $3, $4, $5, 'text/plain', $6, 'h', $7, now())"#,
    )
    .bind(&artifact)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(bot)
    .bind(name)
    .bind(i64::try_from(content.len()).unwrap_or(0))
    .bind(&key)
    .execute(pool)
    .await
    .unwrap();
    artifact
}

fn file_block(artifact: &str, name: &str, size: i64) -> MessageBlock {
    MessageBlock::File {
        artifact_id: artifact.to_owned(),
        mime_type: "text/plain".to_owned(),
        name: name.to_owned(),
        size,
    }
}

async fn box_read(stub: &StubProvider, reference: &str, path: &str) -> Option<Vec<u8>> {
    let computer = rakazo_adapters::computers::ComputerRef {
        id: reference.to_owned(),
        bot_id: "home".to_owned(),
        kind: "fake".to_owned(),
        provider_ref: reference.to_owned(),
        fresh: None,
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    };
    stub.read_file(&computer, path, &AdapterContext::new("t", "s", "u"), None)
        .await
        .ok()
}

/// Poll a spawned task to completion within a budget
/// (a borrowed handle cannot sit inside `timeout`).
async fn wait_finished<T>(task: &tokio::task::JoinHandle<T>, budget: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + budget;
    while !task.is_finished() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn second_run_waits_for_release_then_starts() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "wait1").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let run_a = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w1", 1).await;
        let run_b = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w2", 1).await;
        let a = computer(
            &pool,
            &fx,
            stub.clone(),
            &run_a,
            &fx.bot1,
            "user",
            "w1",
            1,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        let b = computer(
            &pool,
            &fx,
            stub.clone(),
            &run_b,
            &fx.bot1,
            "user",
            "w2",
            1,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        a.get("tool", "shell").await.unwrap();
        let b_task = {
            let b = Arc::clone(&b);
            tokio::spawn(async move { b.get("tool", "shell").await })
        };
        // The second run waits while the first holds the lease.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !b_task.is_finished(),
            "the second start waits for the release"
        );
        a.release().await;
        assert!(
            wait_finished(&b_task, Duration::from_secs(5)).await,
            "starts within 5 s of the release"
        );
        let started = b_task.await.unwrap().unwrap();
        assert_eq!(started.row.id, fx.team);
        assert_eq!(started.row.state, "running");
        b.release().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ten_waiters_never_two_holders() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "wait10").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let done = Arc::new(AtomicUsize::new(0));
        let mut computers = Vec::new();
        let mut seeds = Vec::new();
        for index in 0..10 {
            let worker = format!("w{index}");
            let run = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", &worker, 1).await;
            seeds.push((run, worker));
        }
        let mut tasks = Vec::new();
        for (run, worker) in &seeds {
            let rc = computer(
                &pool,
                &fx,
                stub.clone(),
                run,
                &fx.bot1,
                "user",
                worker,
                1,
                AbortSignal::new(),
                vec![],
                vec![],
                vec![],
            );
            computers.push(Arc::clone(&rc));
            let counter = Arc::clone(&done);
            tasks.push(tokio::spawn(async move {
                let outcome = rc.get("tool", "shell").await;
                if outcome.is_ok() {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                outcome
            }));
        }
        // Before any release, at most one waiter may hold.
        tokio::time::sleep(Duration::from_millis(700)).await;
        let early = done.load(Ordering::SeqCst);
        assert!(early <= 1, "never two holders at once (saw {early})");
        // Release rounds hand the lease on until all ten ran.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while done.load(Ordering::SeqCst) < 10 && tokio::time::Instant::now() < deadline {
            // Only a computer whose tool already got it lets
            // go, as a settled run would (never mid-start).
            for rc in &computers {
                if rc.started().is_some() {
                    rc.release().await;
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        assert_eq!(
            done.load(Ordering::SeqCst),
            10,
            "every waiter eventually ran"
        );
        for task in tasks {
            let _ = task.await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn expired_lease_reclaimed_with_higher_fence() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fence").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let run_a = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w1", 1).await;
        let a = computer(&pool, &fx, stub.clone(), &run_a, &fx.bot1, "user", "w1", 1, AbortSignal::new(), vec![], vec![], vec![]);
        let ready_a = a.get("tool", "shell").await.unwrap();
        let lease_a: ExecutionLease = ready_a.lease.clone().expect("team lease");
        // The worker dies: its lease lapses without release.
        sqlx::query(
            r#"UPDATE computer_execution_leases SET "expiresAt" = now() - interval '1 minute' WHERE "computerId" = $1"#,
        )
        .bind(&fx.team)
        .execute(&pool)
        .await
        .unwrap();
        let renewed = rakazo_computers::leases::renew_lease(&pool, Some(&lease_a)).await;
        assert!(!renewed.unwrap(), "a lapsed lease cannot renew");
        let run_b = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w2", 1).await;
        let b = computer(&pool, &fx, stub.clone(), &run_b, &fx.bot1, "user", "w2", 1, AbortSignal::new(), vec![], vec![], vec![]);
        let ready_b = b.get("tool", "shell").await.unwrap();
        let lease_b = ready_b.lease.expect("team lease");
        assert_eq!(lease_b.fence, lease_a.fence + 1, "the fence grew past the dead worker");
        b.release().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn helper_run_yields_to_waiting_person() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "yield").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let run_x = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "wx", 1).await;
        let run_p = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "wp", 1).await;
        let run_h = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "helper", "wh", 1).await;
        let x = computer(
            &pool,
            &fx,
            stub.clone(),
            &run_x,
            &fx.bot1,
            "user",
            "wx",
            1,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        x.get("tool", "shell").await.unwrap();
        let person = computer(
            &pool,
            &fx,
            stub.clone(),
            &run_p,
            &fx.bot1,
            "user",
            "wp",
            1,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        let person_task = {
            let person = Arc::clone(&person);
            tokio::spawn(async move { person.get("tool", "shell").await })
        };
        // Let the person run mark its wait.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let helper = computer(
            &pool,
            &fx,
            stub.clone(),
            &run_h,
            &fx.bot1,
            "helper",
            "wh",
            1,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        let helper_task = {
            let helper = Arc::clone(&helper);
            tokio::spawn(async move { helper.get("tool", "shell").await })
        };
        x.release().await;
        settle_run(&pool, &run_x).await;
        // The person's run takes the freed lease first.
        assert!(
            wait_finished(&person_task, Duration::from_secs(15)).await,
            "the person's run starts first"
        );
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !helper_task.is_finished(),
            "the helper still waits behind the person"
        );
        person.release().await;
        settle_run(&pool, &run_p).await;
        assert!(
            wait_finished(&helper_task, Duration::from_secs(15)).await,
            "the helper runs after the person"
        );
        helper.release().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn computer_changed_while_waiting_errors() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "changed").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let run_x = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "wx", 1).await;
        let x = computer(&pool, &fx, stub.clone(), &run_x, &fx.bot1, "user", "wx", 1, AbortSignal::new(), vec![], vec![], vec![]);
        x.get("tool", "shell").await.unwrap();
        let run_b = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "wb", 1).await;
        let b = computer(&pool, &fx, stub.clone(), &run_b, &fx.bot1, "user", "wb", 1, AbortSignal::new(), vec![], vec![], vec![]);
        let b_task = {
            let b = Arc::clone(&b);
            tokio::spawn(async move { b.get("tool", "shell").await })
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        // The bot is switched to its own computer mid-wait.
        sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
            .bind(&fx.dedicated)
            .bind(&fx.bot1)
            .execute(&pool)
            .await
            .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), b_task).await;
        let error = outcome
            .expect("the wait ends")
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&error, rakazo_worker::run_tools::reply::ToolError::Failed(text) if text.contains("computer changed")),
            "changed error surfaces: {error:?}"
        );
        x.release().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn maintenance_claim_blocks_lease_until_cleared() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "maint").await;
        let stub = Arc::new(StubProvider::new("fake"));
        sqlx::query(r#"UPDATE computers SET "maintenanceId" = 'other-op' WHERE id = $1"#)
            .bind(&fx.team)
            .execute(&pool)
            .await
            .unwrap();
        let run = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w1", 1).await;
        let rc = computer(
            &pool,
            &fx,
            stub.clone(),
            &run,
            &fx.bot1,
            "user",
            "w1",
            1,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        let task = {
            let rc = Arc::clone(&rc);
            tokio::spawn(async move { rc.get("tool", "shell").await })
        };
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!task.is_finished(), "maintenance refuses the lease");
        sqlx::query(r#"UPDATE computers SET "maintenanceId" = NULL WHERE id = $1"#)
            .bind(&fx.team)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            wait_finished(&task, Duration::from_secs(5)).await,
            "starts once maintenance clears"
        );
        let started = task.await.unwrap().unwrap();
        assert_eq!(started.row.state, "running");
        rc.release().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn three_tools_share_one_start() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "shared").await;
        sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
            .bind(&fx.dedicated)
            .bind(&fx.bot1)
            .execute(&pool)
            .await
            .unwrap();
        let mut stub = StubProvider::new("fake");
        let provisions = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&provisions);
        stub.provision_hook = Some(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(150));
        }));
        let stub = Arc::new(stub);
        let run = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w1", 1).await;
        let rc = computer(
            &pool,
            &fx,
            stub.clone(),
            &run,
            &fx.bot1,
            "user",
            "w1",
            1,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let rc = Arc::clone(&rc);
            tasks.push(tokio::spawn(async move { rc.get("tool", "shell").await }));
        }
        let mut refs = HashSet::new();
        for task in tasks {
            let ready = task.await.unwrap().unwrap();
            refs.insert(ready.reference.provider_ref);
        }
        assert_eq!(
            provisions.load(Ordering::SeqCst),
            1,
            "one underlying start served all three tools"
        );
        assert_eq!(refs.len(), 1, "all three share the one machine");
        rc.release().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn cancel_during_wait_and_start() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "cancel").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let run_x = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "wx", 1).await;
        let x = computer(
            &pool,
            &fx,
            stub.clone(),
            &run_x,
            &fx.bot1,
            "user",
            "wx",
            1,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        x.get("tool", "shell").await.unwrap();
        let run_b = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "wb", 1).await;
        let controller = AbortController::new();
        let signal = controller.signal();
        let b = computer(
            &pool,
            &fx,
            stub.clone(),
            &run_b,
            &fx.bot1,
            "user",
            "wb",
            1,
            signal,
            vec![],
            vec![],
            vec![],
        );
        let b_task = {
            let b = Arc::clone(&b);
            tokio::spawn(async move { b.get("tool", "shell").await })
        };
        tokio::time::sleep(Duration::from_millis(400)).await;
        controller.abort();
        let outcome = tokio::time::timeout(Duration::from_secs(5), b_task).await;
        assert!(outcome.is_ok(), "cancel ends the wait promptly");
        let row = lease_row(&pool, &fx.team, &fx.bot1)
            .await
            .expect("holder row");
        assert!(row.1, "the holder's lease still stands");
        assert!(
            b.started().is_none(),
            "nothing started for the cancelled run"
        );
        x.release().await;

        // Cancel during the start itself leaves no booting row.
        sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
            .bind(&fx.dedicated)
            .bind(&fx.bot1)
            .execute(&pool)
            .await
            .unwrap();
        let mut stub2 = StubProvider::new("fake");
        stub2.provision_hook = Some(Arc::new(|| {
            std::thread::sleep(Duration::from_millis(400));
        }));
        let stub2 = Arc::new(stub2);
        let run_c = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "wc", 1).await;
        let controller2 = AbortController::new();
        let c = computer(
            &pool,
            &fx,
            stub2,
            &run_c,
            &fx.bot1,
            "user",
            "wc",
            1,
            controller2.signal(),
            vec![],
            vec![],
            vec![],
        );
        let c_task = {
            let c = Arc::clone(&c);
            tokio::spawn(async move { c.get("tool", "shell").await })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        controller2.abort();
        let _ = tokio::time::timeout(Duration::from_secs(5), c_task).await;
        let state: String = sqlx::query_scalar(r#"SELECT state FROM computers WHERE id = $1"#)
            .bind(&fx.dedicated)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_ne!(state, "booting", "the cancelled start rolled back");
        c.release().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn cancel_during_save_reverts_suspending() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "cancelsave").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let run = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w1", 1).await;
        let controller = AbortController::new();
        let rc = computer(
            &pool,
            &fx,
            stub.clone(),
            &run,
            &fx.bot1,
            "user",
            "w1",
            1,
            controller.signal(),
            vec![],
            vec![],
            vec![],
        );
        rc.get("tool", "shell").await.unwrap();
        stub.export_script
            .lock()
            .expect("export lock")
            .push_back(Err(rakazo_adapters::computers::SandboxError::Other(
                "boom".to_owned(),
            )));
        rc.mark_dirty();
        controller.abort();
        let outcome = rc.save(SaveReason::TurnEnd).await;
        assert!(outcome.is_err(), "a cancelled save throws: {outcome:?}");
        let state: String = sqlx::query_scalar(r#"SELECT state FROM computers WHERE id = $1"#)
            .bind(&fx.team)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "running", "the suspending claim reverted");
        rc.release().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn run_without_tools_starts_nothing() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "unused").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let run = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "routine", "w1", 1).await;
        let rc = computer(
            &pool,
            &fx,
            stub.clone(),
            &run,
            &fx.bot1,
            "routine",
            "w1",
            1,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        rc.release().await;
        let row: (String, Option<String>) =
            sqlx::query_as(r#"SELECT state, "providerRef" FROM computers WHERE id = $1"#)
                .bind(&fx.team)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, "stopped");
        assert_eq!(row.1, None);
        let leases: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM computer_execution_leases WHERE "computerId" = $1"#,
        )
        .bind(&fx.team)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(leases, 0, "no lease row was written");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn current_and_recent_files_copied() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "files").await;
        sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
            .bind(&fx.dedicated)
            .bind(&fx.bot1)
            .execute(&pool)
            .await
            .unwrap();
        let stub = Arc::new(StubProvider::new("fake"));
        let current = seed_artifact(&pool, &fx, &fx.bot1, "notes.txt", b"hello-current").await;
        let recent_art = seed_artifact(&pool, &fx, &fx.bot1, "old.txt", b"old-bytes").await;
        let recent_blocks = vec![FileBlockRef {
            artifact_id: recent_art.clone(),
            mime_type: "text/plain".to_owned(),
            name: "old.txt".to_owned(),
        }];
        let recent = vec![MaterializedFile {
            name: "old.txt".to_owned(),
            mime_type: "text/plain".to_owned(),
            size: 9,
            path: format!("attachments/{recent_art}.txt"),
        }];
        let run = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w1", 1).await;
        let rc = computer(
            &pool,
            &fx,
            stub.clone(),
            &run,
            &fx.bot1,
            "user",
            "w1",
            1,
            AbortSignal::new(),
            vec![file_block(&current, "notes.txt", 13)],
            recent,
            recent_blocks,
        );
        let ready = rc.get("tool", "shell").await.unwrap();
        let current_path = format!("attachments/{current}.txt");
        let got = box_read(&stub, &ready.reference.provider_ref, &current_path).await;
        assert_eq!(got.as_deref(), Some(b"hello-current".as_slice()));
        let recent_path = format!("attachments/{recent_art}.txt");
        let got = box_read(&stub, &ready.reference.provider_ref, &recent_path).await;
        assert_eq!(got.as_deref(), Some(b"old-bytes".as_slice()));
        // An edit on the machine survives the next start's recent copy.
        let computer_ref = ready.reference.clone();
        stub.write_file(
            &computer_ref,
            PortableFile {
                path: recent_path.clone(),
                content: b"USER-EDIT".to_vec(),
                executable: false,
            },
            &AdapterContext::new("t", &fx.space, &fx.user),
        )
        .await
        .unwrap();
        rc.release().await;
        let run2 = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w2", 1).await;
        let rc2 = computer(
            &pool,
            &fx,
            stub.clone(),
            &run2,
            &fx.bot1,
            "user",
            "w2",
            1,
            AbortSignal::new(),
            vec![],
            vec![MaterializedFile {
                name: "old.txt".to_owned(),
                mime_type: "text/plain".to_owned(),
                size: 9,
                path: recent_path.clone(),
            }],
            vec![FileBlockRef {
                artifact_id: recent_art.clone(),
                mime_type: "text/plain".to_owned(),
                name: "old.txt".to_owned(),
            }],
        );
        let ready2 = rc2.get("tool", "shell").await.unwrap();
        let got = box_read(&stub, &ready2.reference.provider_ref, &recent_path).await;
        assert_eq!(
            got.as_deref(),
            Some(b"USER-EDIT".as_slice()),
            "the recent copy preserves what is already there"
        );
        rc2.release().await;

        // A current-turn file whose artifact vanished names itself.
        let run3 = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w3", 1).await;
        let rc3 = computer(
            &pool,
            &fx,
            stub.clone(),
            &run3,
            &fx.bot1,
            "user",
            "w3",
            1,
            AbortSignal::new(),
            vec![file_block("art_ghost", "ghost.txt", 4)],
            vec![],
            vec![],
        );
        let error = rc3.get("tool", "shell").await.unwrap_err();
        assert!(
            matches!(&error, rakazo_worker::run_tools::reply::ToolError::Failed(text) if text.contains("ghost.txt")),
            "the missing file is named: {error:?}"
        );
        rc3.release().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn earlier_queue_keeps_newest_twenty_and_skips_removed() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "earlier").await;
        sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
            .bind(&fx.dedicated)
            .bind(&fx.bot1)
            .execute(&pool)
            .await
            .unwrap();
        let stub = Arc::new(StubProvider::new("fake"));
        let run = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w1", 1).await;
        let rc = computer(
            &pool,
            &fx,
            stub.clone(),
            &run,
            &fx.bot1,
            "user",
            "w1",
            1,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        let ready = rc.get("tool", "shell").await.unwrap();
        let reference = ready.reference.provider_ref.clone();
        let mut queued = Vec::new();
        let mut ids = Vec::new();
        for index in 0..41 {
            let artifact =
                seed_artifact(&pool, &fx, &fx.bot1, &format!("f{index}.txt"), b"body").await;
            ids.push(artifact.clone());
            queued.push(file_block(&artifact, &format!("f{index}.txt"), 4));
        }
        rc.queue_files(queued);
        rc.sync_files().await.unwrap();
        let newest = box_read(&stub, &reference, &format!("attachments/{}.txt", ids[40])).await;
        assert!(newest.is_some(), "the newest listed file was copied");
        let twentieth = box_read(&stub, &reference, &format!("attachments/{}.txt", ids[21])).await;
        assert!(twentieth.is_some(), "the twentieth newest was copied");
        let dropped = box_read(&stub, &reference, &format!("attachments/{}.txt", ids[20])).await;
        assert!(
            dropped.is_none(),
            "the twenty-first newest fell out of the queue"
        );
        // A queued file removed before the sync is skipped quietly.
        let gone = seed_artifact(&pool, &fx, &fx.bot1, "gone.txt", b"gone").await;
        let kept = seed_artifact(&pool, &fx, &fx.bot1, "kept.txt", b"kept").await;
        rc.queue_files(vec![
            file_block(&gone, "gone.txt", 4),
            file_block(&kept, "kept.txt", 4),
        ]);
        sqlx::query(r#"DELETE FROM artifacts WHERE id = $1"#)
            .bind(&gone)
            .execute(&pool)
            .await
            .unwrap();
        rc.sync_files().await.unwrap();
        let kept_body = box_read(&stub, &reference, &format!("attachments/{kept}.txt")).await;
        assert_eq!(kept_body.as_deref(), Some(b"kept".as_slice()));
        rc.release().await;
    })
    .await;
}

async fn revision(pool: &PgPool, computer: &str) -> String {
    sqlx::query_scalar(r#"SELECT "homeRevision" FROM computers WHERE id = $1"#)
        .bind(computer)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn script_files(stub: &StubProvider, name: &str) {
    stub.export_script
        .lock()
        .expect("export lock")
        .push_back(Ok(vec![PortableFile {
            path: name.to_owned(),
            content: b"saved".to_vec(),
            executable: false,
        }]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn save_conditions() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "savecond").await;
        sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
            .bind(&fx.dedicated)
            .bind(&fx.bot1)
            .execute(&pool)
            .await
            .unwrap();
        let stub = Arc::new(StubProvider::new("fake"));
        let run = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "w1", 1).await;
        let rc = computer(&pool, &fx, stub.clone(), &run, &fx.bot1, "user", "w1", 1, AbortSignal::new(), vec![], vec![], vec![]);
        rc.get("tool", "shell").await.unwrap();
        // Not dirty: nothing saves.
        rc.save(SaveReason::TurnEnd).await.unwrap();
        assert_eq!(revision(&pool, &fx.dedicated).await, "rev1");
        // Dirty: the save records a revision.
        rc.mark_dirty();
        script_files(&stub, "x.txt");
        rc.save(SaveReason::TurnEnd).await.unwrap();
        let saved = revision(&pool, &fx.dedicated).await;
        assert_ne!(saved, "rev1", "a dirty save recorded a revision");
        // Held for a takeover: the save skips.
        rc.set_held_for_takeover(true);
        rc.mark_dirty();
        script_files(&stub, "y.txt");
        rc.save(SaveReason::TurnEnd).await.unwrap();
        assert_eq!(revision(&pool, &fx.dedicated).await, saved, "held screen skips the save");
        rc.set_held_for_takeover(false);
        rc.release().await;

        // Team: another bot's live lease blocks the claim.
        let run_t = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "wt", 1).await;
        sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
            .bind(&fx.team)
            .bind(&fx.bot1)
            .execute(&pool)
            .await
            .unwrap();
        let rc_t = computer(&pool, &fx, stub.clone(), &run_t, &fx.bot1, "user", "wt", 1, AbortSignal::new(), vec![], vec![], vec![]);
        rc_t.get("tool", "shell").await.unwrap();
        sqlx::query(
            r#"INSERT INTO computer_execution_leases (id, "computerId", "botId", "runId", fence, "expiresAt", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, 1, now() + interval '1 hour', now(), now())"#,
        )
        .bind(format!("lease_{}", nonce()))
        .bind(&fx.team)
        .bind(&fx.bot2)
        .bind(format!("run_other_{}", nonce()))
        .execute(&pool)
        .await
        .unwrap();
        rc_t.mark_dirty();
        script_files(&stub, "z.txt");
        rc_t.save(SaveReason::TurnEnd).await.unwrap();
        assert_eq!(revision(&pool, &fx.team).await, "rev1", "foreign lease blocks the claim");
        let state: String = sqlx::query_scalar(r#"SELECT state FROM computers WHERE id = $1"#)
            .bind(&fx.team)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "running", "no suspending claim was left behind");
        sqlx::query(r#"DELETE FROM computer_execution_leases WHERE "botId" = $1"#)
            .bind(&fx.bot2)
            .execute(&pool)
            .await
            .unwrap();
        rc_t.mark_dirty();
        script_files(&stub, "z.txt");
        rc_t.save(SaveReason::TurnEnd).await.unwrap();
        assert_ne!(revision(&pool, &fx.team).await, "rev1", "clearing the lease lets it save");
        rc_t.release().await;

        // Resume: a still-running row nobody holds saves
        // without this run starting anything; a held screen skips.
        let run_r = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "wr", 1).await;
        let rc_r = computer(&pool, &fx, stub.clone(), &run_r, &fx.bot1, "user", "wr", 1, AbortSignal::new(), vec![], vec![], vec![]);
        rc_r.set_resume_checkpoint(true);
        let before = revision(&pool, &fx.team).await;
        rc_r.mark_dirty();
        script_files(&stub, "r.txt");
        rc_r.save(SaveReason::ResumeTurnEnd).await.unwrap();
        assert_ne!(revision(&pool, &fx.team).await, before, "the resumed turn saved");
        sqlx::query(
            r#"UPDATE computers SET "controlHolder" = 'user', "controlLeaseExpiresAt" = now() + interval '1 hour' WHERE id = $1"#,
        )
        .bind(&fx.team)
        .execute(&pool)
        .await
        .unwrap();
        let before = revision(&pool, &fx.team).await;
        rc_r.mark_dirty();
        script_files(&stub, "r2.txt");
        rc_r.save(SaveReason::ResumeTurnEnd).await.unwrap();
        assert_eq!(revision(&pool, &fx.team).await, before, "a held screen skips the resume save");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn dedicated_computer_fence_tombstone_grows() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fence2").await;
        sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
            .bind(&fx.dedicated)
            .bind(&fx.bot1)
            .execute(&pool)
            .await
            .unwrap();
        let stub = Arc::new(StubProvider::new("fake"));
        let run_a = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "wa", 3).await;
        let a = computer(
            &pool,
            &fx,
            stub.clone(),
            &run_a,
            &fx.bot1,
            "user",
            "wa",
            3,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        let ready_a = a.get("tool", "shell").await.unwrap();
        let lease_a = ready_a.lease.expect("dedicated fence lease");
        assert_eq!(lease_a.fence, 4, "the fence starts above the run fence");
        a.release().await;
        let row = lease_row(&pool, &fx.dedicated, &fx.bot1)
            .await
            .expect("fence row");
        assert!(!row.1, "release expires the row in place");
        let run_b = seed_run(&pool, &fx, &fx.bot1, &fx.thread1, "user", "wb", 3).await;
        let b = computer(
            &pool,
            &fx,
            stub.clone(),
            &run_b,
            &fx.bot1,
            "user",
            "wb",
            3,
            AbortSignal::new(),
            vec![],
            vec![],
            vec![],
        );
        let ready_b = b.get("tool", "shell").await.unwrap();
        assert_eq!(
            ready_b.lease.expect("fence").fence,
            5,
            "the tombstone fence keeps growing"
        );
        b.release().await;
    })
    .await;
}
