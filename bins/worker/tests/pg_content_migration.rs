//! H1b gated PG proof: the content migration seals legacy plaintext
//! `messages`/`events`/`tasks` rows (search tokens generated), a rerun
//! is a no-op, decrypt restores plaintext with empty tokens, and the
//! sealed values open through the same located helpers the live paths
//! use. Also: routine writers seal task prompts when a ring is wired,
//! and the worker mirror prompt opens back to the original text.

use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::{
    ContentKeyRing, open_json_located, open_mirror_prompt, open_prompt_text,
};
use rakazo_db::{ContentMigrationMode, RoutineRepository, migrate_content};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool, Row, postgres::PgPoolOptions};

fn with_search_path(url: &str, schema: &str) -> String {
    let token = format!("-c+search_path%3D{schema}");
    let (base, fragment) = match url.split_once('#') {
        Some((b, f)) => (b, format!("#{f}")),
        None => (url, String::new()),
    };
    let Some((head, query)) = base.split_once('?') else {
        return format!("{base}?options={token}{fragment}");
    };
    let mut parts: Vec<String> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    match parts.iter_mut().find(|p| p.starts_with("options=")) {
        Some(p) => {
            p.push('+');
            p.push_str(&token);
        }
        None => parts.push(format!("options={token}")),
    }
    format!("{head}?{}{fragment}", parts.join("&"))
}

fn location(table: &str, column: &str, row_id: &str, owner: &str) -> ContentLocation {
    ContentLocation {
        table: table.to_string(),
        column: column.to_string(),
        row_id: row_id.to_string(),
        owner: owner.to_string(),
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_content_migration_seals_and_restores() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // SAFETY: gated test owns the process env; set before ring derivation.
    unsafe {
        std::env::set_var("ENCRYPTION_KEY", "cd".repeat(32));
    }
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let schema = format!("rakazo_cmig_{}", run.replace('-', "_"));
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
        .execute(&admin)
        .await
        .expect("create isolated schema");
    let scoped_url = with_search_path(&url, &schema);
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&scoped_url)
        .await
        .expect("connect scoped TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
    let ring = ContentKeyRing::from_process_env().expect("ring from ENCRYPTION_KEY");
    let space = format!("space_mig_{run}");
    let bot = format!("bot_mig_{run}");
    let user = format!("user_mig_{run}");
    let thread = format!("thread_mig_{run}");
    let message = format!("msg_mig_{run}");
    let event = format!("evt_mig_{run}");
    let task = format!("task_mig_{run}");

    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Mig')"#)
        .bind(&space)
        .bind(&space)
        .execute(&pool)
        .await
        .expect("seed space");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt") VALUES ($1,$2,$3,'MigBot','blue',now())"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .execute(&pool)
    .await
    .expect("seed bot");
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "botId", "userId") VALUES ($1,$2,$3,$4)"#)
        .bind(&thread)
        .bind(&space)
        .bind(&bot)
        .bind(&user)
        .execute(&pool)
        .await
        .expect("seed thread");
    let blocks = json!([{ "kind": "text", "text": "alpha beta launch codes" }]);
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "searchTokens")
           VALUES ($1,$2,0,'user',$3,ARRAY[]::integer[])"#,
    )
    .bind(&message)
    .bind(&thread)
    .bind(&blocks)
    .execute(&pool)
    .await
    .expect("seed message");
    sqlx::query(
        r#"INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload)
           VALUES ($1,$2,$3,$4,0,'agent.tool.called',$5)"#,
    )
    .bind(&event)
    .bind(&space)
    .bind(&thread)
    .bind(&bot)
    .bind(json!({ "name": "echo", "messageId": "m-1", "secret": "s3cr3t-value" }))
    .execute(&pool)
    .await
    .expect("seed event");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'Log in with KESTREL-4471','queued',now())"#,
    )
    .bind(&task)
    .bind(&space)
    .bind(&bot)
    .bind(&thread)
    .bind(&user)
    .execute(&pool)
    .await
    .expect("seed task");

    // Encrypt: everything seals, tokens generated.
    let report = migrate_content(&pool, &ring, ContentMigrationMode::Encrypt, 2)
        .await
        .expect("encrypt migration");
    let progress = |table: &str| report.iter().find(|p| p.table == table).unwrap();
    assert_eq!(progress("messages").updated, 1, "{report:?}");
    assert_eq!(progress("events").updated, 1, "{report:?}");
    assert_eq!(progress("tasks").updated, 1, "{report:?}");

    // Tasks: rkz1-sealed at rest, opens back through the located reader.
    let row = sqlx::query("SELECT prompt FROM tasks WHERE id = $1")
        .bind(&task)
        .fetch_one(&pool)
        .await
        .unwrap();
    let sealed_prompt: String = row.get("prompt");
    assert!(sealed_prompt.starts_with("rkz1:"), "prompt sealed: {sealed_prompt}");
    assert!(!sealed_prompt.contains("KESTREL"), "no plaintext at rest");
    assert_eq!(
        open_prompt_text(&ring, &location("tasks", "prompt", &task, &thread), &space, &sealed_prompt)
            .unwrap(),
        "Log in with KESTREL-4471"
    );

    // Events: secret sealed, queryable plain key kept beside it.
    let row = sqlx::query("SELECT payload FROM events WHERE id = $1")
        .bind(&event)
        .fetch_one(&pool)
        .await
        .unwrap();
    let payload: Value = row.get("payload");
    let payload_text = payload.to_string();
    assert!(payload_text.contains("$sealed"), "payload sealed: {payload_text}");
    assert!(!payload_text.contains("s3cr3t-value"), "secret not at rest");
    assert_eq!(payload["messageId"], "m-1", "plain key kept queryable");
    let opened = open_json_located(&ring, &location("events", "payload", &event, &thread), &space, &payload)
        .unwrap();
    assert_eq!(opened["secret"], "s3cr3t-value", "payload opens back");

    // Messages: blocks sealed, tokens generated, opens back.
    let row = sqlx::query(
        r#"SELECT blocks, cardinality("searchTokens") AS n FROM messages WHERE id = $1"#,
    )
    .bind(&message)
    .fetch_one(&pool)
    .await
    .unwrap();
    let sealed_blocks: Value = row.get("blocks");
    assert!(sealed_blocks.to_string().contains("$sealed"), "blocks sealed");
    assert!(!sealed_blocks.to_string().contains("alpha beta"), "no plaintext at rest");
    assert!(row.get::<i32, _>("n") > 0, "search tokens generated");
    let opened_blocks = open_json_located(
        &ring,
        &location("messages", "blocks", &message, &thread),
        &space,
        &sealed_blocks,
    )
    .unwrap();
    assert_eq!(opened_blocks, blocks, "blocks open back verbatim");

    // Rerun is a no-op.
    let again = migrate_content(&pool, &ring, ContentMigrationMode::Encrypt, 2)
        .await
        .expect("encrypt rerun");
    assert!(
        again.iter().all(|p| p.updated == 0),
        "idempotent rerun: {again:?}"
    );

    // Routine writers seal with a ring wired: create + testRun end to end.
    rakazo_worker::run_store::ensure_run_schema(&pool)
        .await
        .expect("rakazo_runs schema");
    let repo = RoutineRepository::new(pool.clone())
        .with_keyring(std::sync::Arc::new(
            ContentKeyRing::from_process_env().unwrap(),
        ));
    let routine_id = format!("routine_mig_{run}");
    let mut rec = rakazo_db::RoutineRecord {
        id: routine_id.clone(),
        space_id: space.clone(),
        bot_id: bot.clone(),
        user_id: user.clone(),
        thread_id: Some(thread.clone()),
        name: "Daily".to_string(),
        prompt: "Summarize the inbox".to_string(),
        crons: vec!["0 9 * * *".to_string()],
        timezone: "UTC".to_string(),
        active: true,
        notify: true,
        in_chat: false,
        remember_items: false,
        computer_prompt_hash: None,
        webhook_enabled: false,
        github_enabled: false,
        message_provider: None,
        email_senders: None,
        event_filters: json!({}),
        model_provider: None,
        model_id: None,
        thinking_level: None,
        watch: None,
        watch_state: None,
        last_run_at_ms: None,
        next_run_at_ms: None,
        ends_at_ms: None,
        account_failures: 0,
        failure_paused_at_ms: None,
        failure_paused: false,
        resume_on_restore: false,
        member_user_id: None,
        created_at_ms: 1_767_225_600_000,
        updated_at_ms: 1_767_225_600_000,
    };
    rec.updated_at_ms = rec.created_at_ms;
    repo.create(&rec).await.expect("seed routine via repository");
    let (run_id, _group, created) = repo
        .create_test_run(
            &space,
            &user,
            &routine_id,
            &bot,
            &thread,
            "Summarize the inbox at once",
            Some(&format!("routine-run:{user}:n1")),
            &format!("task_mig_run_{run}"),
            &format!("run_mig_{run}"),
            None,
            None,
            None,
            1_767_225_600_000,
        )
        .await
        .expect("test run via repository");
    assert!(created);
    let task_row = sqlx::query("SELECT prompt FROM tasks WHERE id = $1")
        .bind(format!("task_mig_run_{run}"))
        .fetch_one(&pool)
        .await
        .unwrap();
    let routine_task_prompt: String = task_row.get("prompt");
    assert!(
        routine_task_prompt.starts_with("rkz1:"),
        "routine task prompt sealed by writer: {routine_task_prompt}"
    );

    // Mirror prompt sealed by the claim path opens back verbatim.
    let key = rakazo_db::ensure_current_key(&pool, &ring, &space)
        .await
        .unwrap()
        .expect("space key");
    let sealed_mirror = rakazo_auth::content_rows::seal_mirror_prompt(
        &key,
        &location("rakazo_runs", "prompt", &run_id, &thread),
        "Summarize the inbox at once",
    );
    assert_eq!(
        open_mirror_prompt(&ring, &location("rakazo_runs", "prompt", &run_id, &thread), &sealed_mirror)
            .unwrap(),
        "Summarize the inbox at once"
    );

    // Decrypt restores plaintext (rollback shape), tokens emptied.
    let report = migrate_content(&pool, &ring, ContentMigrationMode::Decrypt, 2)
        .await
        .expect("decrypt migration");
    assert!(report.iter().any(|p| p.table == "tasks" && p.updated >= 1), "{report:?}");
    let row = sqlx::query("SELECT prompt FROM tasks WHERE id = $1")
        .bind(&task)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("prompt"), "Log in with KESTREL-4471");
    let row = sqlx::query(r#"SELECT cardinality("searchTokens") AS n FROM messages WHERE id = $1"#)
        .bind(&message)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row.get::<i32, _>("n"), 0, "tokens emptied on decrypt");

    for sql in [
        "DELETE FROM messages WHERE \"threadId\" = $1",
        "DELETE FROM events WHERE \"spaceId\" = $1",
        "DELETE FROM tasks WHERE \"spaceId\" = $1",
        "DELETE FROM routines WHERE \"spaceId\" = $1",
        "DELETE FROM runs WHERE \"spaceId\" = $1",
        "DELETE FROM threads WHERE \"spaceId\" = $1",
        "DELETE FROM bots WHERE \"spaceId\" = $1",
        "DELETE FROM space_keys WHERE \"spaceId\" = $1",
        "DELETE FROM spaces WHERE id = $1",
    ] {
        let _ = sqlx::query(sql).bind(&space).execute(&pool).await;
    }
    unsafe {
        std::env::remove_var("ENCRYPTION_KEY");
    }
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE")))
        .execute(&admin)
        .await
        .expect("drop isolated schema");
    admin.close().await;
}

fn _unused(_: &PgPool) {}
