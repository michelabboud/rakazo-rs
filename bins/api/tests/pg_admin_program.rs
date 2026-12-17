//! OPS-3 acceptance: the `rakazo_admin` operator program —
//! usage errors before the database (P1), JSON/text output
//! (P3), sanitised errors (P4), account-by-email (P5), the
//! bot email-policy commands (E1–E5), `bot webhook-key`
//! (W1–W4), and SIGTERM while waiting (P7). The webhook
//! ingest route is not mounted in the Rust API yet, so W3's
//! route check is proven at the database level instead
//! (pointer updated, old secret row gone, sealed value
//! opens to the printed key).

use std::process::Stdio;

use serde_json::{Value, json};
use sqlx::ConnectOptions as _;
use sqlx::{PgPool, Row};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const KEY: &str = "ops3-admin-test-encryption-key";
const API_URL: &str = "https://api.example.test";

fn admin_command(database_url: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_rakazo_admin"));
    command
        .env_clear()
        .env("DATABASE_URL", database_url)
        .env("ENCRYPTION_KEY", KEY)
        .env("API_URL", API_URL)
        .kill_on_drop(true);
    command
}

async fn run_admin(database_url: &str, args: &[&str]) -> std::process::Output {
    let mut command = admin_command(database_url);
    command.args(args);
    tokio::time::timeout(std::time::Duration::from_secs(60), command.output())
        .await
        .expect("admin command finishes")
        .expect("admin command spawns")
}

fn spawn_admin(database_url: &str, args: &[&str]) -> tokio::process::Child {
    let mut command = admin_command(database_url);
    command.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    command.spawn().expect("admin command spawns")
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn code(output: &std::process::Output) -> i32 {
    output.status.code().expect("exit code, not signal")
}

/// The template-copy database the fixture hands this test,
/// as a URL a child process can connect with.
fn db_url(pool: &PgPool) -> String {
    let base = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL set");
    let options: sqlx::postgres::PgConnectOptions =
        base.trim().parse().expect("parse TEST_DATABASE_URL");
    let dbname = pool
        .connect_options()
        .get_database()
        .expect("pool has a database")
        .to_owned();
    options.database(&dbname).to_url_lossy().as_str().to_owned()
}

async fn seed_user(pool: &PgPool, id: &str, email: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1, 'Test User', $2, now())"#,
    )
    .bind(id)
    .bind(email)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_bot(pool: &PgPool, bot_id: &str, user_id: &str, archived: bool) {
    sqlx::query("INSERT INTO organization (id, name, slug, \"createdAt\") VALUES ('org1', 'Org', 'org1', now()) ON CONFLICT (id) DO NOTHING")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO spaces (id, \"organizationId\", name) VALUES ('sp1', 'org1', 'Space') ON CONFLICT (id) DO NOTHING")
        .execute(pool)
        .await
        .unwrap();
    if archived {
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt", "archivedAt")
               VALUES ($1, 'sp1', $2, 'Bot', 'blue', now(), now())"#,
        )
        .bind(bot_id)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    } else {
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
               VALUES ($1, 'sp1', $2, 'Bot', 'blue', now())"#,
        )
        .bind(bot_id)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn policy_events(pool: &PgPool, user_id: &str) -> Vec<Value> {
    sqlx::query(
        r#"SELECT metadata FROM security_events
           WHERE type = 'bot_email.policy.changed' AND "userId" = $1
           ORDER BY "createdAt""#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|row| row.try_get("metadata").unwrap())
    .collect()
}

// Acceptance 1, 2, 6 (usage half): every usage error exits
// 2 before the database is opened — the URL is unreachable,
// so reaching for it would fail differently (and slowly).
#[tokio::test]
async fn pg_admin_usage_errors_exit_2_before_the_database() {
    let unreachable = "postgres://u:p@127.0.0.1:1/nope";
    for args in [
        &[][..],
        &["nope"][..],
        &["bot"][..],
        &["bot", "email-policy", "status"][..],
        &["bot", "email-policy", "status", "a@b.c", "extra"][..],
        &["bot", "email-policy", "status", "a@b.c", "--rotate"][..],
        &["bot", "email-policy", "limit", "a@b.c", "1001"][..],
        &["bot", "email-policy", "limit", "a@b.c", "01"][..],
        &["bot", "email-policy", "replies", "a@b.c", "maybe"][..],
        &["bot", "webhook-key"][..],
        &["bot", "webhook-key", "bad id!"][..],
        &["bot", "webhook-key", "b1", "--bogus"][..],
        &["bot", "webhook-key", "b1", "b2"][..],
    ] {
        let output = run_admin(unreachable, args).await;
        assert_eq!(code(&output), 2, "args {args:?}: {}", stderr(&output));
        assert!(
            stderr(&output).starts_with("Usage: rakazo_admin <command> [--json]\n"),
            "args {args:?}: {}",
            stderr(&output)
        );
        assert!(stdout(&output).is_empty(), "args {args:?}");
    }
    // Flags may stand before the words and repeat (P1): with
    // an unreachable database this gets past parsing to the
    // connection failure, not usage.
    let output = run_admin(
        unreachable,
        &["--json", "bot", "webhook-key", "b1", "--json"],
    )
    .await;
    assert_eq!(code(&output), 1);
    assert!(!stderr(&output).starts_with("Usage:"));
}

// Acceptance 4 (P4): a database error's stderr text contains
// neither the URL nor the password.
#[tokio::test]
async fn pg_admin_db_error_hides_url_and_password() {
    let url = "postgres://operator:hunter2pw@127.0.0.1:1/rakazo";
    let output = run_admin(url, &["bot", "email-policy", "status", "a@b.c"]).await;
    assert_eq!(code(&output), 1);
    let err = stderr(&output);
    assert!(!err.contains("hunter2pw"), "{err}");
    assert!(!err.contains(url), "{err}");
    assert!(!err.contains("postgres://"), "{err}");
}

// Acceptance 3 (P3) and 5 (P5): --json is one parsable
// line; accounts whose addresses differ only by case are
// refused as not exactly one.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_admin_json_output_and_case_variant_refusal() {
    pg_test_schema::with_schema(async |pool| {
        let url = db_url(&pool);
        seed_user(&pool, "u1", "Person@Example.test").await;

        let output = run_admin(
            &url,
            &["bot", "email-policy", "status", "person@example.TEST", "--json"],
        )
        .await;
        assert_eq!(code(&output), 0, "{}", stderr(&output));
        let out = stdout(&output);
        assert_eq!(out.lines().count(), 1, "{out}");
        let parsed: Value = serde_json::from_str(out.trim()).expect("one JSON line");
        assert_eq!(parsed["dailyLimit"], json!(10));
        assert_eq!(parsed["replies"], json!(false));
        assert_eq!(parsed["recipients"], json!([]));

        seed_user(&pool, "u2", "person@example.test").await;
        let output = run_admin(
            &url,
            &["bot", "email-policy", "status", "PERSON@example.test"],
        )
        .await;
        assert_eq!(code(&output), 1);
        assert_eq!(stderr(&output).trim(), "No single account has that email");
    })
    .await;
}

// Acceptance 6 (write half), 7, and E5 reporting: limit and
// replies set values, allow dedups at the end with normalised
// recipients, every change records its event, status lists.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_admin_email_policy_flow() {
    pg_test_schema::with_schema(async |pool| {
        let url = db_url(&pool);
        seed_user(&pool, "u1", "owner@example.test").await;
        let email = "owner@example.test";

        let out = run_admin(&url, &["bot", "email-policy", "limit", email, "0"]).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        assert!(stdout(&out).starts_with("Daily recipient allowance: 0\n"));
        let out = run_admin(&url, &["bot", "email-policy", "limit", email, "1000"]).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        assert!(stdout(&out).starts_with("Daily recipient allowance: 1000\n"));

        let out = run_admin(&url, &["bot", "email-policy", "allow", email, "Friend@Example.COM"]).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        assert!(stdout(&out).contains("Approved recipients: 1\n"));
        let out = run_admin(&url, &["bot", "email-policy", "allow", email, "Friend@example.com", "--json"]).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        let parsed: Value = serde_json::from_str(stdout(&out).trim()).unwrap();
        assert_eq!(parsed["recipientCount"], json!(1));

        let events = policy_events(&pool, "u1").await;
        let allows: Vec<&Value> = events
            .iter()
            .filter(|event| event["change"] == "allow")
            .collect();
        assert_eq!(allows.len(), 2, "{events:?}");
        assert_eq!(allows[0]["changed"], json!(true));
        assert_eq!(allows[1]["changed"], json!(false));
        // The shared metadata filter redacts email-shaped
        // values in both implementations (TS `redactBindings`
        // in `securityEventMetadata`).
        assert_eq!(allows[0]["recipient"], json!("[Redacted]"));
        assert_eq!(allows[0]["by"], json!("operator"));
        assert_eq!(allows[0]["previousRecipientCount"], json!(0));
        assert_eq!(allows[0]["recipientCount"], json!(1));

        let out = run_admin(&url, &["bot", "email-policy", "replies", email, "on"]).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        assert!(stdout(&out).contains("External replies: on\n"));

        let out = run_admin(&url, &["bot", "email-policy", "status", email]).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        assert_eq!(
            stdout(&out),
            "Daily recipient allowance: 1000\nExternal replies: on\nApproved recipients: 1\nFriend@example.com\n"
        );

        let out = run_admin(&url, &["bot", "email-policy", "deny", email, "Friend@example.com"]).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        assert!(stdout(&out).contains("Approved recipients: 0\n"));
        let stored: Vec<String> =
            sqlx::query_scalar(r#"SELECT "botEmailAllowedRecipients" FROM "user" WHERE id = 'u1'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(stored.is_empty());
    })
    .await;
}

// Acceptance 8 (E2): the address changes while the command
// waits for the row lock — refused, nothing applied.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_admin_email_changed_while_waiting() {
    pg_test_schema::with_schema(async |pool| {
        let url = db_url(&pool);
        seed_user(&pool, "u1", "first@example.test").await;

        let mut tx = pool.begin().await.unwrap();
        sqlx::query(r#"SELECT id FROM "user" WHERE id = 'u1' FOR NO KEY UPDATE"#)
            .execute(&mut *tx)
            .await
            .unwrap();
        let child = spawn_admin(
            &url,
            &["bot", "email-policy", "allow", "first@example.test", "pal@example.com"],
        );
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        sqlx::query(r#"UPDATE "user" SET email = 'second@example.test' WHERE id = 'u1'"#)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let output = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            child.wait_with_output(),
        )
        .await
        .expect("child finishes")
        .unwrap();
        assert_eq!(code(&output), 1);
        assert_eq!(
            stderr(&output).trim(),
            "Account email changed while waiting; no policy change was applied"
        );
        let recipients: Vec<String> =
            sqlx::query_scalar(r#"SELECT "botEmailAllowedRecipients" FROM "user" WHERE id = 'u1'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(recipients.is_empty());
    })
    .await;
}

async fn stored_webhook_key(pool: &PgPool, bot_id: &str) -> Option<(String, String)> {
    sqlx::query(
        r#"SELECT b."webhookSecretId" AS sid, s.ciphertext AS ct
           FROM bots b JOIN secrets s ON s.id = b."webhookSecretId" WHERE b.id = $1"#,
    )
    .bind(bot_id)
    .fetch_optional(pool)
    .await
    .unwrap()
    .map(|row| (row.try_get("sid").unwrap(), row.try_get("ct").unwrap()))
}

fn opened(pool_key: &(String, String)) -> String {
    rakazo_auth::secret_seal::open_secret(KEY, &pool_key.0, &pool_key.1)
        .expect("stored secret opens")
}

// Acceptance 9 (W3, W4) at the database level: create,
// refuse to reprint, rotate replaces and deletes the old
// secret; the credential.changed event is recorded.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_admin_webhook_key_lifecycle() {
    pg_test_schema::with_schema(async |pool| {
        let url = db_url(&pool);
        seed_user(&pool, "u1", "owner@example.test").await;
        seed_bot(&pool, "bot1", "u1", false).await;

        let out = run_admin(&url, &["bot", "webhook-key", "bot1", "--json"]).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        let created: Value = serde_json::from_str(stdout(&out).trim()).unwrap();
        assert_eq!(created["created"], json!(true));
        assert_eq!(created["botId"], json!("bot1"));
        assert_eq!(
            created["url"],
            json!("https://api.example.test/api/v1/bots/bot1/webhook")
        );
        let key1 = created["key"].as_str().unwrap().to_owned();
        assert!(key1.starts_with("whsec_"));
        let stored = stored_webhook_key(&pool, "bot1").await.expect("secret stored");
        assert_eq!(opened(&stored), key1);
        let event: Option<Value> = sqlx::query_scalar(
            r#"SELECT metadata FROM security_events
               WHERE type = 'credential.changed' AND "userId" = 'u1' AND "spaceId" = 'sp1'"#,
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        let event = event.expect("credential.changed recorded");
        assert_eq!(event["procedure"], json!("admin.bot.webhookKey"));
        assert_eq!(event["by"], json!("operator"));

        // Existing key is never printed again without rotate.
        let out = run_admin(&url, &["bot", "webhook-key", "bot1"]).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        assert_eq!(
            stdout(&out),
            "https://api.example.test/api/v1/bots/bot1/webhook\nThis bot already has a webhook key. --rotate replaces it.\n"
        );
        let out = run_admin(&url, &["bot", "webhook-key", "bot1", "--json"]).await;
        let again: Value = serde_json::from_str(stdout(&out).trim()).unwrap();
        assert_eq!(again["created"], json!(false));
        assert!(again.get("key").is_none());

        // Rotate replaces: pointer moves, old secret row gone.
        let out = run_admin(&url, &["bot", "webhook-key", "bot1", "--rotate", "--json"]).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        let rotated: Value = serde_json::from_str(stdout(&out).trim()).unwrap();
        let key2 = rotated["key"].as_str().unwrap().to_owned();
        assert_ne!(key2, key1);
        let stored2 = stored_webhook_key(&pool, "bot1").await.expect("secret stored");
        assert_eq!(opened(&stored2), key2);
        let old_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM secrets WHERE id = $1")
                .bind(&stored.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(old_rows, 0, "replaced secret row deleted");
    })
    .await;
}

// Acceptance 10 (W3): two starts at once make one key.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_admin_webhook_key_two_starts_make_one_key() {
    pg_test_schema::with_schema(async |pool| {
        let url = db_url(&pool);
        seed_user(&pool, "u1", "owner@example.test").await;
        seed_bot(&pool, "bot1", "u1", false).await;

        let first = spawn_admin(&url, &["bot", "webhook-key", "bot1", "--json"]);
        let second = spawn_admin(&url, &["bot", "webhook-key", "bot1", "--json"]);
        let (a, b) = tokio::join!(first.wait_with_output(), second.wait_with_output());
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(code(&a), 0, "{}", stderr(&a));
        assert_eq!(code(&b), 0, "{}", stderr(&b));
        let ja: Value = serde_json::from_str(stdout(&a).trim()).unwrap();
        let jb: Value = serde_json::from_str(stdout(&b).trim()).unwrap();
        let created = [ja["created"] == json!(true), jb["created"] == json!(true)]
            .iter()
            .filter(|flag| **flag)
            .count();
        assert_eq!(created, 1, "{ja} {jb}");
        let secrets: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM secrets WHERE \"spaceId\" = 'sp1' AND kind = 'webhook'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(secrets, 1);
    })
    .await;
}

// Acceptance 11 (W1): unknown and archived bots refuse.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_admin_webhook_key_unknown_and_archived() {
    pg_test_schema::with_schema(async |pool| {
        let url = db_url(&pool);
        seed_user(&pool, "u1", "owner@example.test").await;
        seed_bot(&pool, "botarch", "u1", true).await;

        let out = run_admin(&url, &["bot", "webhook-key", "nosuchbot"]).await;
        assert_eq!(code(&out), 1);
        assert_eq!(stderr(&out).trim(), "No bot has that id");

        let out = run_admin(&url, &["bot", "webhook-key", "botarch"]).await;
        assert_eq!(code(&out), 1);
        assert_eq!(stderr(&out).trim(), "That bot is archived; restore it first");
    })
    .await;
}

// Acceptance 12 (P7): SIGTERM while waiting for the lock
// exits 143 and changes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_admin_sigterm_while_waiting_exits_143() {
    pg_test_schema::with_schema(async |pool| {
        let url = db_url(&pool);
        seed_user(&pool, "u1", "owner@example.test").await;

        let mut tx = pool.begin().await.unwrap();
        sqlx::query(r#"SELECT id FROM "user" WHERE id = 'u1' FOR NO KEY UPDATE"#)
            .execute(&mut *tx)
            .await
            .unwrap();
        let child = spawn_admin(
            &url,
            &["bot", "email-policy", "limit", "owner@example.test", "5"],
        );
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let pid = child.id().expect("child pid");
        let status = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .expect("kill runs");
        assert!(status.success());
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            child.wait_with_output(),
        )
        .await
        .expect("child exits after SIGTERM")
        .unwrap();
        assert_eq!(output.status.code(), Some(143));
        drop(tx);

        let limit: i32 =
            sqlx::query_scalar(r#"SELECT "botEmailDailyLimit" FROM "user" WHERE id = 'u1'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(limit, 10, "nothing changed");
    })
    .await;
}

