//! H13 gated PG proof: PgComputerStore lifecycle over Postgres —
//! reserve-on-boot with quota, computer_runs recording, control
//! takeover/heartbeat/release against the real actor, stop ending
//! the run, and re-boot resuming the same reserved row.

use std::sync::Arc;

use rakazo_api::rpc_computer2::{
    ComputerSupervisor, FakeSupervisor, PgComputerStore, PreviewImage, ScreenSession,
    SupervisorCall, SupervisorError,
};

/// FakeSupervisor plus a boot that returns a machine reference (the
/// logging fake returns None, which leaves provider_ref unset).
struct BootSupervisor(FakeSupervisor);

#[async_trait::async_trait]
impl ComputerSupervisor for BootSupervisor {
    async fn boot(&self, call: &SupervisorCall) -> Result<Option<String>, SupervisorError> {
        self.0.boot(call).await?;
        Ok(Some(format!("machine-{}", call.bot_id)))
    }
    async fn stop(&self, call: &SupervisorCall) -> Result<(), SupervisorError> {
        self.0.stop(call).await
    }
    async fn connect_screen(
        &self,
        call: &SupervisorCall,
        interactive: bool,
    ) -> Result<ScreenSession, SupervisorError> {
        self.0.connect_screen(call, interactive).await
    }
    async fn connect_terminal(
        &self,
        call: &SupervisorCall,
    ) -> Result<Option<String>, SupervisorError> {
        self.0.connect_terminal(call).await
    }
    async fn observe(
        &self,
        call: &SupervisorCall,
    ) -> Result<Option<PreviewImage>, SupervisorError> {
        self.0.observe(call).await
    }
    async fn apply_input(
        &self,
        call: &SupervisorCall,
        mapped: &serde_json::Value,
    ) -> Result<(), SupervisorError> {
        self.0.apply_input(call, mapped).await
    }
    async fn verify_provider(
        &self,
        provider: &str,
        values: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), SupervisorError> {
        self.0.verify_provider(provider, values).await
    }
    fn sign_in_url(&self, provider: &str, user_id: &str) -> Result<String, SupervisorError> {
        self.0.sign_in_url(provider, user_id)
    }
    fn sign_in_available(&self, provider: &str) -> bool {
        self.0.sign_in_available(provider)
    }
    fn exchange_sign_in(&self, provider: &str, code: &str) -> Result<(), SupervisorError> {
        self.0.exchange_sign_in(provider, code)
    }
}
use rakazo_contracts::ids::{Actor, Id};
use serde_json::json;

fn actor(user: &str, space: &str) -> Actor {
    Actor {
        user_id: Id::new(user.to_owned()).unwrap(),
        space_id: Id::new(space.to_owned()).unwrap(),
        email: format!("{user}@example.test"),
        is_deployment_owner: false,
    }
}

async fn seed_bot(pool: &sqlx::PgPool, tag: &str, bot: &str, user: &str, space: &str) {
    let _ = tag;
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $1, 'PGC', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("org-{space}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'PGC') ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(space)
    .bind(format!("org-{space}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "updatedAt") VALUES ($1, 'PGC', $2, now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'owner', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("orgmember-{user}"))
    .bind(format!("org-{space}"))
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $2, $3, $4, 'owner', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("member-{user}"))
    .bind(space)
    .bind(format!("org-{space}"))
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots ("id", "spaceId", "userId", "name", "color", "updatedAt")
           VALUES ($1, $2, $3, 'PGC Bot', 'blue', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(bot)
    .bind(space)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_computer_lifecycle_runs_and_control() {
    let _url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // SAFETY: gated test owns the process env for its duration.
    unsafe {
        std::env::set_var("SANDBOX_MAX_COMPUTERS_PER_USER", "1");
    }
    pg_test_schema::with_schema(async move |pool| {

    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let space = format!("space_pgc_{run}");
    let user_a = format!("user_pgc_a_{run}");
    let user_b = format!("user_pgc_b_{run}");
    let bot1 = format!("bot_pgc1_{run}");
    let bot2 = format!("bot_pgc2_{run}");
    seed_bot(&pool, &run, &bot1, &user_a, &space).await;
    seed_bot(&pool, &run, &bot2, &user_a, &space).await;
    seed_bot(&pool, &run, &format!("bot_pgc_b_{run}"), &user_b, &space).await;

    let store = PgComputerStore::new(pool.clone(), Arc::new(BootSupervisor(FakeSupervisor::new())));
    let a = actor(&user_a, &space);
    let b = actor(&user_b, &space);

    // Boot reserves the row and starts a run.
    let booted = store
        .dispatch_pg("computer", "boot", &json!({"botId": bot1}), &a)
        .await
        .unwrap();
    assert_eq!(booted["state"], "running", "{booted}");

    let row_id: String = sqlx::query_scalar(r#"SELECT "id" FROM "computers" WHERE "homeKey" = $1"#)
        .bind(&bot1)
        .fetch_one(&pool)
        .await
        .unwrap();
    let linked: Option<String> = sqlx::query_scalar(r#"SELECT "computerId" FROM "bots" WHERE "id" = $1"#)
        .bind(&bot1)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(linked.as_deref(), Some(row_id.as_str()), "bot linked to its computer");
    let open_runs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "computer_runs" WHERE "computerId" = $1 AND "endedAt" IS NULL"#,
    )
    .bind(&row_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open_runs, 1);

    // Quota: a second dedicated computer for the same user is refused.
    let refused = store
        .dispatch_pg("computer", "boot", &json!({"botId": bot2}), &a)
        .await;
    let err = refused.expect_err("second computer exceeds user limit 1");
    assert_eq!(err.code, "BAD_REQUEST", "{err:?}");
    assert_eq!(err.message, "User computer limit (1) reached");

    // Control: A takes over; B sees controlledByOther and conflicts.
    let takeover = store
        .dispatch_pg("computer", "takeover", &json!({"botId": bot1}), &a)
        .await
        .unwrap();
    let lease = takeover["leaseId"].as_str().unwrap().to_owned();
    let status_b = store
        .dispatch_pg("computer", "status", &json!({"botId": bot1}), &b)
        .await
        .unwrap();
    assert_eq!(status_b["controlledByOther"], true, "{status_b}");
    assert!(status_b.get("controlLeaseId").is_none_or(|v| v.is_null()));

    let b_takeover = store
        .dispatch_pg("computer", "takeover", &json!({"botId": bot1}), &b)
        .await;
    assert_eq!(b_takeover.unwrap_err().status, 409);

    let b_heartbeat = store
        .dispatch_pg(
            "computer",
            "heartbeat",
            &json!({"botId": bot1, "controlLeaseId": lease}),
            &b,
        )
        .await;
    assert_eq!(b_heartbeat.unwrap_err().message, "Computer control ended.");

    store
        .dispatch_pg(
            "computer",
            "heartbeat",
            &json!({"botId": bot1, "controlLeaseId": lease}),
            &a,
        )
        .await
        .unwrap();

    // Release by holder, then stop ends the run.
    store
        .dispatch_pg("computer", "release", &json!({"botId": bot1, "leaseId": lease}), &a)
        .await
        .unwrap();
    let holder: String =
        sqlx::query_scalar(r#"SELECT "controlHolder" FROM "computers" WHERE "id" = $1"#)
            .bind(&row_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    // TS `RELEASED_CONTROL`: a release clears the holder.
    assert_eq!(holder, "none");

    let stopped = store
        .dispatch_pg("computer", "stop", &json!({"botId": bot1}), &a)
        .await
        .unwrap();
    assert_eq!(stopped["state"], "stopped", "{stopped}");
    let ended: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "computer_runs" WHERE "computerId" = $1 AND "endedAt" IS NOT NULL AND "endReason" = 'stopped'"#,
    )
    .bind(&row_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(ended, 1);

    // Re-boot resumes the same reserved row with a fresh run.
    let rebooted = store
        .dispatch_pg("computer", "boot", &json!({"botId": bot1}), &a)
        .await
        .unwrap();
    assert_eq!(rebooted["state"], "running");
    let row_after: String = sqlx::query_scalar(r#"SELECT "id" FROM "computers" WHERE "homeKey" = $1"#)
        .bind(&bot1)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row_after, row_id);
    let runs: i64 =
        sqlx::query_scalar(r##"SELECT COUNT(*) FROM "computer_runs" WHERE "computerId" = $1"##)
            .bind(&row_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(runs, 2, "second boot opens a second run record");

    unsafe {
        std::env::remove_var("SANDBOX_MAX_COMPUTERS_PER_USER");
    }
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_stop_refuses_while_another_bot_run_is_active_as_runtime_login() {
    use sqlx::ConnectOptions as _;
    pg_test_schema::with_schema(async move |pool| {
        let run = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let space = format!("space_pgs_{run}");
        let user = format!("user_pgs_{run}");
        let bot1 = format!("bot_pgs1_{run}");
        let bot2 = format!("bot_pgs2_{run}");
        seed_bot(&pool, &run, &bot1, &user, &space).await;
        seed_bot(&pool, &run, &bot2, &user, &space).await;

        // The runtime login owns every computer-store transaction
        // (T2): boot through it, then stop must refuse while bot2 has
        // an active canonical run on the same computer (T5 landed
        // canonical settlement, so the guard reads true state).
        let login = format!("pgs_app_{run}");
        let password = format!("pw-{run}");
        let options = (*pool.connect_options()).clone();
        let runtime_url = options
            .clone()
            .username(&login)
            .password(&password)
            .to_url_lossy()
            .to_string();
        rakazo_db::runtime_role::provision_runtime_role(&pool, &runtime_url)
            .await
            .unwrap();
        let runtime_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.username(&login).password(&password))
            .await
            .unwrap();
        let store = PgComputerStore::new(
            runtime_pool.clone(),
            Arc::new(BootSupervisor(FakeSupervisor::new())),
        );
        let a = actor(&user, &space);

        let booted = store
            .dispatch_pg("computer", "boot", &json!({"botId": bot1}), &a)
            .await
            .unwrap();
        assert_eq!(booted["state"], "running", "{booted}");
        let row_id: String =
            sqlx::query_scalar(r#"SELECT "id" FROM "computers" WHERE "homeKey" = $1"#)
                .bind(&bot1)
                .fetch_one(&pool)
                .await
                .unwrap();

        // bot2 shares the computer and has an active run in a shared thread.
        sqlx::query(r#"UPDATE "bots" SET "computerId" = $1 WHERE "id" = $2"#)
            .bind(&row_id)
            .bind(&bot2)
            .execute(&pool)
            .await
            .unwrap();
        let thread = format!("thread_pgs_{run}");
        sqlx::query(
            r#"INSERT INTO "threads" (id, "spaceId", "userId", "botId") VALUES ($1, $2, $3, $4)"#,
        )
        .bind(&thread)
        .bind(&space)
        .bind(&user)
        .bind(&bot2)
        .execute(&pool)
        .await
        .unwrap();
        let task = format!("task_pgs_{run}");
        sqlx::query(
            r#"INSERT INTO "tasks" (id, "spaceId", "threadId", "botId", "userId", status, prompt, "updatedAt")
               VALUES ($1, $2, $3, $4, $5, 'running', 'fixture', now())"#,
        )
        .bind(&task)
        .bind(&space)
        .bind(&thread)
        .bind(&bot2)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        let other_run = format!("run_pgs_{run}");
        sqlx::query(
            r#"INSERT INTO "runs" (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "updatedAt")
               VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', now())"#,
        )
        .bind(&other_run)
        .bind(&space)
        .bind(&bot2)
        .bind(&thread)
        .bind(&task)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();

        let refused = store
            .dispatch_pg("computer", "stop", &json!({"botId": bot1}), &a)
            .await
            .unwrap_err();
        assert_eq!(refused.status, 409, "{refused:?}");
        assert_eq!(
            refused.message, "Other Team bots are still using this computer",
            "{refused:?}"
        );
        let state: String = sqlx::query_scalar(r#"SELECT "state" FROM "computers" WHERE "id" = $1"#)
            .bind(&row_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "running", "the claim reverted after the refusal");

        // The other run settles (T5 canonical state), then stop proceeds.
        sqlx::query(r#"UPDATE "runs" SET status = 'completed', "completedAt" = now() WHERE id = $1"#)
            .bind(&other_run)
            .execute(&pool)
            .await
            .unwrap();
        let stopped = store
            .dispatch_pg("computer", "stop", &json!({"botId": bot1}), &a)
            .await
            .unwrap();
        assert_eq!(stopped["state"], "stopped", "{stopped}");

        drop(store);
        runtime_pool.close().await;
        let admin_url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP ROLE IF EXISTS \"{login}\"")))
            .execute(&admin)
            .await
            .unwrap();
        admin.close().await;
    })
    .await;
}
