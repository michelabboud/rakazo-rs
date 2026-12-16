//! Adoption and own-migration tests (OPS-2 T1-T6, M5-M7, S3/S4;
//! acceptance items 1-7, 13, 14). Each test creates a fresh throwaway
//! database on the cluster named by TEST_DATABASE_URL and drops it
//! after. Runtime logins are cluster-global, so the one test that
//! provisions uses a unique login and drops the role at the end.

use rakazo_db::adopt::{AdoptMode, adopt};
use rakazo_db::migrate::{Migration, migrate_all, migrate_with};
use rakazo_db::own_migrations::{ensure_current, shipped_migrations};
use rakazo_db::runtime_role::provision_runtime_role;
use rakazo_db::schema_export::{BASE_SCHEMA_SQL, BASE_TS_MIGRATIONS};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, Connection as _, PgPool, Row};

fn test_options() -> PgConnectOptions {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
        .parse()
        .expect("parse TEST_DATABASE_URL")
}

fn nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

async fn with_fresh_db<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool, String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(test_options())
        .await
        .unwrap();
    let dbname = format!("adopt_{}", nonce().replace('-', "_"));
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_lazy_with(test_options().database(&dbname));
    let joined = tokio::spawn(exercise(pool.clone(), dbname.clone())).await;
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS \"{dbname}\" WITH (FORCE)"
    )))
    .execute(&admin)
    .await
    .unwrap();
    admin.close().await;
    if let Err(join_error) = joined {
        std::panic::resume_unwind(join_error.into_panic());
    }
}

fn runtime_url(login: &str, password: &str, dbname: &str) -> String {
    use sqlx::ConnectOptions as _;
    test_options()
        .username(login)
        .password(password)
        .database(dbname)
        .to_url_lossy()
        .to_string()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn empty_database_gets_base_steps_login_and_stable_digest() {
    with_fresh_db(|pool, dbname| async move {
        let outcome = adopt(&pool, AdoptMode::Apply).await.unwrap();
        assert!(outcome.fresh, "an empty database starts fresh (T1)");

        let report = migrate_with(&pool, &shipped_migrations(), None)
            .await
            .unwrap();
        assert_eq!(
            report.applied_now,
            vec!["0001_base", "0010_rust_tables", "0011_queue_triggers"]
        );

        let login = format!("adopt_app_{}", nonce().replace('-', "_"));
        let password = format!("pw-{}", nonce());
        let url = runtime_url(&login, &password, &dbname);
        let first = provision_runtime_role(&pool, &url).await.unwrap();
        assert!(
            first.warning.is_none(),
            "clean provision: {:?}",
            first.warning
        );

        let digest = |pool: PgPool| async move {
            sqlx::query_scalar::<_, Vec<u8>>(
                "SELECT digest FROM rakazo_private.rls_bypass_keys LIMIT 1",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let before = digest(pool.clone()).await;

        // Second run: up to date, same key digest (acceptance 1).
        let outcome = adopt(&pool, AdoptMode::Apply).await.unwrap();
        assert!(!outcome.fresh && !outcome.adopted_now);
        let report = migrate_with(&pool, &shipped_migrations(), None)
            .await
            .unwrap();
        assert!(report.applied_now.is_empty());
        provision_runtime_role(&pool, &url).await.unwrap();
        assert_eq!(digest(pool.clone()).await, before);
        let keys: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_private.rls_bypass_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(keys, 1);

        // The runtime login can use the queue (S5 policy) and sees
        // rakazo_runs rows only inside its own space context.
        let runtime = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(
                test_options()
                    .username(&login)
                    .password(&password)
                    .database(&dbname),
            )
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO public.rakazo_jobs (task, payload, key) \
             VALUES ('probe.task', '{}'::jsonb, 'probe:1')",
        )
        .execute(&runtime)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO public.rakazo_runs (run_id, bot_id, thread_id, prompt, status, space_id) \
             VALUES ('r-a','b','t','p','queued','space-a'), ('r-b','b','t','p','queued','space-b')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut conn = runtime.acquire().await.unwrap();
        let mut tx = conn.begin().await.unwrap();
        sqlx::query("SELECT set_config('app.space_id', 'space-a', true)")
            .execute(&mut *tx)
            .await
            .unwrap();
        let seen: Vec<String> =
            sqlx::query_scalar("SELECT run_id FROM public.rakazo_runs ORDER BY run_id")
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        assert_eq!(seen, vec!["r-a"], "tenant context sees only its space (S5)");
        drop(tx);
        let blind: i64 = sqlx::query_scalar("SELECT count(*) FROM public.rakazo_runs")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(blind, 0, "no context sees nothing (S5)");
        drop(conn);

        runtime.close().await;
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(test_options())
            .await
            .unwrap();
        sqlx::query(AssertSqlSafe(format!("DROP ROLE IF EXISTS \"{login}\"")))
            .execute(&admin)
            .await
            .unwrap();
        admin.close().await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn concurrent_migrators_record_each_step_once() {
    with_fresh_db(|pool, _dbname| async move {
        let shipped = shipped_migrations();
        let (first, second) = tokio::join!(
            migrate_with(&pool, &shipped, None),
            migrate_with(&pool, &shipped, None),
        );
        first.unwrap();
        second.unwrap();
        let recorded: i64 =
            sqlx::query_scalar("SELECT count(*) FROM public.\"rakazo_schema_migrations\"")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            recorded, 3,
            "each step recorded exactly once (acceptance 2)"
        );
    })
    .await;
}

type PrismaRows = Vec<(String, String, bool, bool)>;

/// The finished TS row set of a database at exactly the base state.
fn base_prisma_rows() -> PrismaRows {
    BASE_TS_MIGRATIONS
        .iter()
        .map(|(name, checksum)| (name.to_string(), checksum.to_string(), true, false))
        .collect()
}

/// A TS-made database: base schema applied by hand plus
/// `_prisma_migrations` holding `rows` ((name, checksum, finished,
/// rolled_back) quadruples).
async fn seed_prisma(pool: &PgPool, rows: PrismaRows) {
    sqlx::raw_sql(AssertSqlSafe(BASE_SCHEMA_SQL))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE public.\"_prisma_migrations\" (\
           id text PRIMARY KEY, migration_name varchar(255) NOT NULL, \
           checksum varchar(64) NOT NULL, finished_at timestamptz, \
           rolled_back_at timestamptz, started_at timestamptz NOT NULL DEFAULT now(), \
           logs text, applied_steps_count integer NOT NULL DEFAULT 0)",
    )
    .execute(pool)
    .await
    .unwrap();
    for (index, (name, checksum, finished, rolled_back)) in rows.iter().enumerate() {
        sqlx::query(
            "INSERT INTO public.\"_prisma_migrations\" \
             (id, migration_name, checksum, finished_at, rolled_back_at) \
             VALUES ($1, $2, $3, CASE WHEN $4 THEN now() END, CASE WHEN $5 THEN now() END)",
        )
        .bind(format!("row-{index}"))
        .bind(name)
        .bind(checksum)
        .bind(finished)
        .bind(rolled_back)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn prisma_snapshot(pool: &PgPool) -> String {
    let rows = sqlx::query(
        "SELECT migration_name || '|' || checksum || '|' || (finished_at IS NOT NULL)::text \
         FROM public.\"_prisma_migrations\" ORDER BY migration_name",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.iter()
        .map(|row| row.try_get::<String, _>(0).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ts_made_database_adopts_with_data_untouched() {
    with_fresh_db(|pool, _dbname| async move {
        seed_prisma(&pool, base_prisma_rows()).await;
        let before = prisma_snapshot(&pool).await;

        let outcome = adopt(&pool, AdoptMode::Apply).await.unwrap();
        assert!(
            outcome.adopted_now,
            "0001_base recorded without running it (T2)"
        );

        let report = migrate_with(&pool, &shipped_migrations(), None)
            .await
            .unwrap();
        assert_eq!(
            report.applied_now,
            vec!["0010_rust_tables", "0011_queue_triggers"]
        );
        assert_eq!(prisma_snapshot(&pool).await, before, "T6: never written");
        assert!(ensure_current(&pool).await.unwrap().missing.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn adopt_refusals_change_nothing() {
    // T3: one name missing.
    with_fresh_db(|pool, _| async move {
        let mut rows = base_prisma_rows();
        rows.retain(|r| r.0 != BASE_TS_MIGRATIONS[3].0);
        seed_prisma(&pool, rows).await;
        let error = adopt(&pool, AdoptMode::Apply).await.unwrap_err();
        let text = error.to_string();
        assert!(
            text.starts_with("This database is older than this release expects:"),
            "{text}"
        );
        assert!(
            text.contains(&format!("Missing: {}.", BASE_TS_MIGRATIONS[3].0)),
            "{text}"
        );
        assert!(no_tracking_table(&pool).await);
    })
    .await;
    // T4: one unknown (newer) name.
    with_fresh_db(|pool, _| async move {
        let mut rows = base_prisma_rows();
        rows.push(("9999_future".into(), "abc".into(), true, false));
        seed_prisma(&pool, rows).await;
        let text = adopt(&pool, AdoptMode::Apply)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            text,
            "This database is newer than this release: use a release that knows 9999_future."
        );
        assert!(no_tracking_table(&pool).await);
    })
    .await;
    // T4: one checksum differs.
    with_fresh_db(|pool, _| async move {
        let mut rows = base_prisma_rows();
        rows[5].1 = "deadbeef".into();
        seed_prisma(&pool, rows).await;
        let text = adopt(&pool, AdoptMode::Apply)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            text,
            format!(
                "Migration {} differs from the one this release knows.",
                BASE_TS_MIGRATIONS[5].0
            )
        );
        assert!(no_tracking_table(&pool).await);
    })
    .await;
    // T4: one row unfinished.
    with_fresh_db(|pool, _| async move {
        let mut rows = base_prisma_rows();
        rows[7].2 = false;
        seed_prisma(&pool, rows).await;
        let text = adopt(&pool, AdoptMode::Apply)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            text,
            format!(
                "Migration {} did not finish: repair it with the TypeScript release first.",
                BASE_TS_MIGRATIONS[7].0
            )
        );
        assert!(no_tracking_table(&pool).await);
    })
    .await;
}

async fn no_tracking_table(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT to_regclass('public.\"rakazo_schema_migrations\"') IS NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn foreign_database_is_refused() {
    with_fresh_db(|pool, _| async move {
        sqlx::query("CREATE TABLE public.unrelated (x int)")
            .execute(&pool)
            .await
            .unwrap();
        let text = adopt(&pool, AdoptMode::Apply)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            text,
            "This database was not made by Rakazo; nothing was changed."
        );
        assert!(no_tracking_table(&pool).await);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn currency_check_names_missing_and_tolerates_unknown() {
    with_fresh_db(|pool, _| async move {
        migrate_all(&pool).await.unwrap();
        let check = ensure_current(&pool).await.unwrap();
        assert_eq!(
            check.missing,
            vec!["0010_rust_tables", "0011_queue_triggers"]
        );
        assert_eq!(
            check.refusal().as_deref(),
            Some(
                "The database is not up to date: run rakazo_migrate first \
                 (missing: 0010_rust_tables, 0011_queue_triggers)."
            )
        );
        // A recorded step from a newer release warns only (M6).
        sqlx::query(
            "INSERT INTO public.\"rakazo_schema_migrations\" (name, checksum) \
             VALUES ('9999_future', 'x')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let check = ensure_current(&pool).await.unwrap();
        assert_eq!(check.unknown, vec!["9999_future"]);
        assert_eq!(check.missing.len(), 2);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn lock_conflict_retries_once_and_non_transaction_step_is_not_repeated() {
    with_fresh_db(|pool, _| async move {
        migrate_with(&pool, &shipped_migrations(), None)
            .await
            .unwrap();

        // Another session holds rakazo_jobs for ~6.5 s: the step's 5 s
        // lock timeout fires (55P03), the 2 s backoff lands after the
        // release, and the retry succeeds (M5, acceptance 6).
        let locker = {
            let pool = pool.clone();
            tokio::spawn(async move {
                let mut conn = pool.acquire().await.unwrap();
                let mut tx = conn.begin().await.unwrap();
                sqlx::query("LOCK TABLE public.rakazo_jobs IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(6500)).await;
                tx.rollback().await.unwrap();
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let probe = Migration::new(
            "0099_retry_probe",
            "CREATE INDEX IF NOT EXISTS rakazo_adopt_retry_idx \
             ON public.rakazo_jobs (task)",
        );
        let started = std::time::Instant::now();
        let report = migrate_with(&pool, &[probe], None).await.unwrap();
        assert_eq!(report.applied_now, vec!["0099_retry_probe"]);
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(5),
            "first attempt waited out the 5 s lock timeout: {:?}",
            started.elapsed()
        );
        locker.await.unwrap();

        // A step that is not one transaction is never retried: it
        // fails at once, records nothing, and a fixed re-run applies.
        let broken = Migration::new(
            "0098_broken_probe",
            "CREATE TABLE IF NOT EXISTS public.adopt_probe (x int); COMMIT; SELECT 1/0;",
        );
        let started = std::time::Instant::now();
        assert!(migrate_with(&pool, &[broken], None).await.is_err());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "no retry waits for a non-transaction step: {:?}",
            started.elapsed()
        );
        let recorded: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM public.\"rakazo_schema_migrations\" \
             WHERE name = '0098_broken_probe'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(recorded, 0);
        let fixed = Migration::new(
            "0098_broken_probe",
            "CREATE TABLE IF NOT EXISTS public.adopt_probe (x int)",
        );
        let report = migrate_with(&pool, &[fixed], None).await.unwrap();
        assert_eq!(report.applied_now, vec!["0098_broken_probe"]);
    })
    .await;
}

struct TriggerSeed {
    space: String,
    user: String,
    bot: String,
    thread: String,
    task: String,
    member_row: String,
}

async fn seed_trigger_family(pool: &PgPool) -> TriggerSeed {
    let n = nonce();
    let seed = TriggerSeed {
        space: format!("space-{n}"),
        user: format!("user-{n}"),
        bot: format!("bot-{n}"),
        thread: format!("thread-{n}"),
        task: format!("task-{n}"),
        member_row: format!("sm-{n}"),
    };
    let org = format!("org-{n}");
    sqlx::query(
        "INSERT INTO organization (id, slug, name, \"createdAt\") VALUES ($1, $1, 'Org', now())",
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO \"user\" (id, email, name, \"updatedAt\") VALUES ($1, $2, 'User', now())",
    )
    .bind(&seed.user)
    .bind(format!("{}@example.test", seed.user))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO member (id, \"organizationId\", \"userId\", role, \"createdAt\") \
         VALUES ($1, $2, $3, 'member', now())",
    )
    .bind(format!("member-{}", seed.user))
    .bind(&org)
    .bind(&seed.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO spaces (id, \"organizationId\", name) VALUES ($1, $2, 'Space')")
        .bind(&seed.space)
        .bind(&org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO space_members (id, \"spaceId\", \"organizationId\", \"userId\", \"createdAt\") \
         VALUES ($1, $2, $3, $4, now())",
    )
    .bind(&seed.member_row)
    .bind(&seed.space)
    .bind(&org)
    .bind(&seed.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO bots (id, \"spaceId\", \"userId\", name, color, \"conversationMode\", \"updatedAt\") \
         VALUES ($1, $2, $3, 'Bot', 'blue', 'shared', now())",
    )
    .bind(&seed.bot)
    .bind(&seed.space)
    .bind(&seed.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO threads (id, \"spaceId\", \"userId\", \"botId\") VALUES ($1, $2, $3, $4)",
    )
    .bind(&seed.thread)
    .bind(&seed.space)
    .bind(&seed.user)
    .bind(&seed.bot)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tasks (id, \"spaceId\", \"threadId\", \"botId\", \"userId\", status, prompt, \"updatedAt\") \
         VALUES ($1, $2, $3, $4, $5, 'queued', 'fixture', now())",
    )
    .bind(&seed.task)
    .bind(&seed.space)
    .bind(&seed.thread)
    .bind(&seed.bot)
    .bind(&seed.user)
    .execute(pool)
    .await
    .unwrap();
    seed
}

async fn insert_messaging_run(pool: &PgPool, seed: &TriggerSeed, run_id: &str) {
    sqlx::query(
        "INSERT INTO runs (id, \"spaceId\", \"botId\", \"threadId\", \"taskId\", \"userId\", status, trigger, \"updatedAt\") \
         VALUES ($1, $2, $3, $4, $5, $6, 'running', 'messaging', now())",
    )
    .bind(run_id)
    .bind(&seed.space)
    .bind(&seed.bot)
    .bind(&seed.thread)
    .bind(&seed.task)
    .bind(&seed.user)
    .execute(pool)
    .await
    .unwrap();
}

async fn job_due_in_seconds(pool: &PgPool, key: &str) -> Option<f64> {
    sqlx::query_scalar("SELECT extract(epoch FROM (run_at - now()))::float8 FROM public.rakazo_jobs WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn queue_triggers_write_rust_jobs_by_owner() {
    with_fresh_db(|pool, _| async move {
        migrate_with(&pool, &shipped_migrations(), None)
            .await
            .unwrap();
        let seed = seed_trigger_family(&pool).await;

        // Completed messaging run: one reply job due in ~90 s (S3).
        insert_messaging_run(&pool, &seed, "run-done").await;
        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = 'run-done'")
            .execute(&pool)
            .await
            .unwrap();
        let due = job_due_in_seconds(&pool, "messaging.reply:run-done")
            .await
            .expect("reply job enqueued");
        assert!((80.0..100.0).contains(&due), "due in 90 s, got {due}");
        let payload: serde_json::Value = sqlx::query_scalar(
            "SELECT payload FROM public.rakazo_jobs WHERE key = 'messaging.reply:run-done'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(payload, serde_json::json!({"runId": "run-done"}));

        // A second terminal transition replaces the same keyed row.
        sqlx::query("UPDATE runs SET status = 'failed' WHERE id = 'run-done'")
            .execute(&pool)
            .await
            .unwrap();
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM public.rakazo_jobs WHERE key = 'messaging.reply:run-done'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rows, 1, "twice is still one row (S3)");

        // Cancelled: due now.
        insert_messaging_run(&pool, &seed, "run-cancel").await;
        sqlx::query("UPDATE runs SET status = 'cancelled' WHERE id = 'run-cancel'")
            .execute(&pool)
            .await
            .unwrap();
        let due = job_due_in_seconds(&pool, "messaging.reply:run-cancel")
            .await
            .expect("cancelled reply job enqueued");
        assert!((-5.0..15.0).contains(&due), "due now, got {due}");

        // Owner typescript and no graphile schema: nothing, no error (S4).
        sqlx::query("UPDATE public.rakazo_queue_owner SET owner = 'typescript'")
            .execute(&pool)
            .await
            .unwrap();
        insert_messaging_run(&pool, &seed, "run-ts").await;
        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = 'run-ts'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            job_due_in_seconds(&pool, "messaging.reply:run-ts")
                .await
                .is_none()
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn canonical_settle_records_terminal_outcome_as_runtime_login() {
    with_fresh_db(|pool, dbname| async move {
        migrate_with(&pool, &shipped_migrations(), None)
            .await
            .unwrap();
        let seed = seed_trigger_family(&pool).await;
        let login = format!("adopt_app_{}", nonce().replace('-', "_"));
        let password = format!("pw-{}", nonce());
        let url = runtime_url(&login, &password, &dbname);
        provision_runtime_role(&pool, &url).await.unwrap();
        let runtime = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(
                test_options()
                    .username(&login)
                    .password(&password)
                    .database(&dbname),
            )
            .await
            .unwrap();

        // A running canonical run with its attempt and task.
        insert_messaging_run(&pool, &seed, "run-settle").await;
        sqlx::query(
            "INSERT INTO tasks (id, \"spaceId\", \"threadId\", \"botId\", \"userId\", status, prompt, \"updatedAt\") \
             VALUES ($1, $2, $3, $4, $5, 'running', 'fixture', now()) \
             ON CONFLICT (id) DO UPDATE SET status = 'running'",
        )
        .bind(&seed.task)
        .bind(&seed.space)
        .bind(&seed.thread)
        .bind(&seed.bot)
        .bind(&seed.user)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE runs SET status = 'running', \"taskId\" = $2, \"leaseOwner\" = 'worker-1', \"leaseFence\" = 3 \
             WHERE id = $1",
        )
        .bind("run-settle")
        .bind(&seed.task)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attempts (id, \"runId\", fence, status) VALUES ('att-1', 'run-settle', 3, 'running')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Foreign-space context: the tenant policy hides the row.
        let mut conn = runtime.acquire().await.unwrap();
        let mut foreign = conn.begin().await.unwrap();
        sqlx::query("SELECT set_config('app.space_id', 'elsewhere', true)")
            .execute(&mut *foreign)
            .await
            .unwrap();
        assert!(
            !rakazo_db::run_cancellation::settle_canonical_run(
                &mut foreign,
                "run-settle",
                "completed",
                None,
            )
            .await
            .unwrap()
        );
        drop(foreign);

        // Own-space context settles runs, attempts and tasks (T5).
        let mut tx = conn.begin().await.unwrap();
        sqlx::query("SELECT set_config('app.space_id', $1, true)")
            .bind(&seed.space)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert!(
            rakazo_db::run_cancellation::settle_canonical_run(
                &mut tx,
                "run-settle",
                "completed",
                None,
            )
            .await
            .unwrap()
        );
        // Already terminal: a second settle changes nothing.
        assert!(
            !rakazo_db::run_cancellation::settle_canonical_run(
                &mut tx,
                "run-settle",
                "failed",
                Some("late failure"),
            )
            .await
            .unwrap()
        );
        tx.commit().await.unwrap();
        drop(conn);

        let status: String =
            sqlx::query_scalar("SELECT status FROM runs WHERE id = 'run-settle'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "completed");
        let cleared: bool = sqlx::query_scalar(
            "SELECT \"completedAt\" IS NOT NULL AND \"leaseOwner\" IS NULL AND error IS NULL \
             FROM runs WHERE id = 'run-settle'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(cleared);
        let attempt: String =
            sqlx::query_scalar("SELECT status FROM attempts WHERE id = 'att-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempt, "completed");
        let task_status: String =
            sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
                .bind(&seed.task)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(task_status, "completed");

        runtime.close().await;
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(test_options())
            .await
            .unwrap();
        sqlx::query(AssertSqlSafe(format!("DROP ROLE IF EXISTS \"{login}\"")))
            .execute(&admin)
            .await
            .unwrap();
        admin.close().await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn departed_member_schedules_calendar_disconnect_job() {
    with_fresh_db(|pool, _| async move {
        migrate_with(&pool, &shipped_migrations(), None)
            .await
            .unwrap();
        let seed = seed_trigger_family(&pool).await;
        let connection = format!("conn-{}", nonce());
        sqlx::query(
            "INSERT INTO meeting_calendar_connections (id, \"spaceId\", \"userId\", provider) \
             VALUES ($1, $2, $3, 'google')",
        )
        .bind(&connection)
        .bind(&seed.space)
        .bind(&seed.user)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("DELETE FROM space_members WHERE id = $1")
            .bind(&seed.member_row)
            .execute(&pool)
            .await
            .unwrap();

        let key = format!("meeting-calendar:disconnect:{connection}");
        let due = job_due_in_seconds(&pool, &key)
            .await
            .expect("disconnect job enqueued (acceptance 14)");
        assert!((55.0..75.0).contains(&due), "due in 65 s, got {due}");
        let (queue_name, payload): (String, serde_json::Value) =
            sqlx::query_as("SELECT queue_name, payload FROM public.rakazo_jobs WHERE key = $1")
                .bind(&key)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(queue_name, format!("meeting-calendar:{connection}"));
        assert_eq!(payload, serde_json::json!({"connectionId": connection}));
        let disconnecting: bool = sqlx::query_scalar(
            "SELECT disconnecting FROM meeting_calendar_connections WHERE id = $1",
        )
        .bind(&connection)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(disconnecting);
    })
    .await;
}
