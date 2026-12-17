//! ACC-8 gated PG acceptance: the first chat — first bot, greeting
//! run, focus card, app cards over the preset path (catalog-fed paths
//! live in the lib tests in rpc_onboarding_pg.rs).

use serde_json::{Value, json};
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-onboarding-secret-32charsx!";
const ENC_KEY: &str = "test-encryption-key-for-onboarding-tests";
const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
    ("ENCRYPTION_KEY", ENC_KEY),
];
const MODEL_ENV: &[(&str, &str)] = &[("OPENROUTER_API_KEY", "sk-test-model-key")];
const MODEL_ENV_NAMES: &[&str] = &[
    "OPENROUTER_API_KEY",
    "ANTHROPIC_API_KEY",
    "PI_DEFAULT_PROVIDER",
    "PI_DEFAULT_MODEL",
    "PI_DEFAULT_CREDENTIALS",
];

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// SAFETY: gated tests own the process env; set before routers build.
unsafe fn set_env(vars: &[(&str, &str)]) {
    for (key, value) in vars {
        unsafe { std::env::set_var(key, value) };
    }
}

/// No model configured: the deployment-default provider has no key.
unsafe fn no_model_env() {
    for key in MODEL_ENV_NAMES {
        unsafe { std::env::remove_var(key) };
    }
}

async fn serve(url: &str, pool: &PgPool) -> String {
    let state = rakazo_api::app::AppState {
        database_url: Some(url.to_owned()),
        pool: Some(pool.clone()),
        device_hub: None,
        paired_computers: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

/// (user_id, cookie header)
async fn signup(client: &reqwest::Client, base: &str, email: &str, name: &str) -> (String, String) {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({ "email": email, "password": "correct horse battery", "name": name }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-up over PG");
    let body = res.json::<Value>().await.unwrap();
    let token = body["token"].as_str().unwrap().to_owned();
    let user_id = body["user"]["id"].as_str().unwrap().to_owned();
    (
        user_id.clone(),
        format!("better-auth.session_token={token}"),
    )
}

async fn space_of(pool: &PgPool, user_id: &str) -> String {
    sqlx::query_scalar(
        r#"SELECT "spaceId" FROM space_members WHERE "userId" = $1 ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("sign-up space")
}

async fn org_of(pool: &PgPool, space_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
        .bind(space_id)
        .fetch_one(pool)
        .await
        .expect("space org")
}

async fn add_member(pool: &PgPool, user_id: &str, org: &str, space: &str, role: &str, run: &str) {
    sqlx::query(
        r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now()) ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("member-{user_id}-{run}"))
    .bind(org)
    .bind(user_id)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "space_members" (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5, now()) ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("sm-{user_id}-{run}"))
    .bind(space)
    .bind(org)
    .bind(user_id)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

/// A fresh space in the same organization, created by `creator`.
async fn new_space(
    pool: &PgPool,
    id: &str,
    org: &str,
    name: &str,
    is_default: bool,
    creator: &str,
) -> String {
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdByUserId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(id)
    .bind(org)
    .bind(name)
    .bind(is_default)
    .bind(creator)
    .execute(pool)
    .await
    .unwrap();
    id.to_owned()
}

async fn rpc(
    client: &reqwest::Client,
    base: &str,
    cookie: Option<&str>,
    space: Option<&str>,
    procedure: &str,
    input: Value,
) -> reqwest::Response {
    let mut req = client
        .post(format!("{base}/rpc/{procedure}"))
        .json(&json!({ "json": input }));
    if let Some(cookie) = cookie {
        req = req.header("cookie", cookie);
    }
    if let Some(space) = space {
        req = req.header("x-rakazo-space-id", space);
    }
    req.send().await.unwrap()
}

async fn rpc_ok(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: &str,
    procedure: &str,
    input: Value,
) -> Value {
    let res = rpc(client, base, Some(cookie), Some(space), procedure, input).await;
    let status = res.status();
    let text = res.text().await.unwrap();
    assert_eq!(status, 200, "{procedure} over PG: {text}");
    serde_json::from_str::<Value>(&text).unwrap()["json"].clone()
}

async fn rpc_status(
    client: &reqwest::Client,
    base: &str,
    cookie: Option<&str>,
    space: &str,
    procedure: &str,
    input: Value,
) -> (u16, Value) {
    let res = rpc(client, base, cookie, Some(space), procedure, input).await;
    let status = res.status().as_u16();
    let text = res.text().await.unwrap();
    (
        status,
        serde_json::from_str::<Value>(&text).unwrap_or(Value::Null),
    )
}

struct SeedBot {
    id: &'static str,
    name: &'static str,
    spawn_key: Option<&'static str>,
    conversation_mode: &'static str,
    archived: bool,
    thread_seq: i32,
}

/// Bot + own thread; the thread id is `thread-<id>`.
async fn seed_bot(pool: &PgPool, space: &str, user: &str, bot: &SeedBot) {
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt",
                             "spawnKey", "conversationMode", "archivedAt")
           VALUES ($1, $2, $3, $4, 'blue', now(), $5, $6, CASE WHEN $7 THEN now() END)"#,
    )
    .bind(bot.id)
    .bind(space)
    .bind(user)
    .bind(bot.name)
    .bind(bot.spawn_key)
    .bind(bot.conversation_mode)
    .bind(bot.archived)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "createdAt", "nextMessageSeq", "nextEventSeq")
           VALUES ($1, $2, $3, $4, now(), $5, $5)"#,
    )
    .bind(format!("thread-{}", bot.id))
    .bind(space)
    .bind(bot.id)
    .bind(user)
    .bind(bot.thread_seq)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_message(
    pool: &PgPool,
    id: &str,
    thread: &str,
    seq: i32,
    role: &str,
    blocks: &Value,
    bot_id: Option<&str>,
    run_id: Option<&str>,
    author: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "runId", "authorUserId", "createdAt")
           VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8, now() + ($3::int * interval '1 second'))"#,
    )
    .bind(id)
    .bind(thread)
    .bind(seq)
    .bind(role)
    .bind(blocks.to_string())
    .bind(bot_id)
    .bind(run_id)
    .bind(author)
    .execute(pool)
    .await
    .unwrap();
}

/// The opened blocks of one stored message (sealed rows open under
/// the env ring; plaintext passes through).
async fn message_blocks(pool: &PgPool, space: &str, _thread: &str, id: &str) -> Value {
    let (blocks, msg_thread): (Value, String) =
        sqlx::query_as(r#"SELECT blocks, "threadId" FROM messages WHERE id = $1"#)
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    match rakazo_auth::content_rows::ContentKeyRing::from_process_env() {
        Some(ring) => {
            rakazo_db::space_keys::load_space_keys(pool, &ring, space)
                .await
                .unwrap();
            rakazo_auth::content_rows::open_json_located(
                &ring,
                &rakazo_auth::content_crypto::ContentLocation {
                    table: "messages".to_owned(),
                    column: "blocks".to_owned(),
                    row_id: id.to_owned(),
                    owner: msg_thread,
                },
                space,
                &blocks,
            )
            .unwrap_or(blocks)
        }
        None => blocks,
    }
}

async fn thread_messages(pool: &PgPool, space: &str, thread: &str) -> Vec<(String, String, Value)> {
    let rows: Vec<(String, String)> =
        sqlx::query_as(r#"SELECT id, role FROM messages WHERE "threadId" = $1 ORDER BY seq ASC"#)
            .bind(thread)
            .fetch_all(pool)
            .await
            .unwrap();
    let mut out = Vec::new();
    for (id, role) in rows {
        let blocks = message_blocks(pool, space, thread, &id).await;
        out.push((id, role, blocks));
    }
    out
}

fn blocks_text(blocks: &Value) -> Vec<String> {
    blocks
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get("text").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Tests 1+3 (model): concurrent firstBot creates one Chief with one
/// queued `created` intro run and no focus card; a later call returns
/// the same bot.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_first_bot_concurrent_and_intro() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        set_env(MODEL_ENV);
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) =
            signup(&client, &base, &format!("onb-first-{run}@example.com"), "Chief User").await;
        let space = space_of(&pool, &user).await;

        let (first, second) = tokio::join!(
            rpc(&client, &base, Some(&cookie), Some(&space), "onboarding/firstBot", json!({})),
            rpc(&client, &base, Some(&cookie), Some(&space), "onboarding/firstBot", json!({})),
        );
        assert_eq!(first.status(), 200);
        assert_eq!(second.status(), 200);
        let first_body: Value = first.json().await.unwrap();
        let second_body: Value = second.json().await.unwrap();
        let bot_id = first_body["json"]["botId"].as_str().expect("botId").to_owned();
        assert_eq!(second_body["json"]["botId"], bot_id, "both calls name one bot");

        let chiefs: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM bots WHERE "spaceId" = $1 AND "spawnKey" = 'onboarding:first'"#,
        )
        .bind(&space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(chiefs, 1);
        let chief: (String, String, bool) = sqlx::query_as(
            r#"SELECT name, color, "notifyOnFinish" FROM bots WHERE id = $1"#,
        )
        .bind(&bot_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(chief, ("Chief".to_owned(), "#FF781C".to_owned(), true));

        // With a model: one queued created run, sealed prompt, no card.
        let runs: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            r#"SELECT r.id, r.status, r.trigger, r."clientNonce" FROM runs r WHERE r."botId" = $1"#,
        )
        .bind(&bot_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(runs.len(), 1, "exactly one intro run: {runs:?}");
        assert_eq!(runs[0].1, "queued");
        assert_eq!(runs[0].2, "created");
        assert_eq!(runs[0].3, None);
        let (prompt, thread_id): (String, String) = sqlx::query_as(
            r#"SELECT t.prompt, t."threadId" FROM tasks t JOIN runs r ON r."taskId" = t.id WHERE r.id = $1"#,
        )
        .bind(&runs[0].0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            !prompt.contains("You were just created"),
            "task prompt stays sealed"
        );
        let mirror: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM rakazo_runs WHERE run_id = $1 AND status = 'queued' AND trigger = 'created'"#,
        )
        .bind(&runs[0].0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(mirror, 1, "mirror row queued");
        let wake: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM rakazo_jobs WHERE key = $1 AND task = 'run.continue'"#,
        )
        .bind(format!("run:{}", runs[0].0))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(wake, 1, "run woken through the queue");

        let messages = thread_messages(&pool, &space, &thread_id).await;
        assert!(messages.is_empty(), "no focus card behind the intro run");

        // Again: same Chief, still one run.
        let again = rpc_ok(&client, &base, &cookie, &space, "onboarding/firstBot", json!({})).await;
        assert_eq!(again["botId"], bot_id);
        let runs_after: i64 =
            sqlx::query_scalar(r#"SELECT COUNT(*) FROM runs WHERE "botId" = $1"#)
                .bind(&bot_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(runs_after, 1);
    })
    .await;
}

/// Test 3 (no model): the focus card posts and no run starts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_first_bot_without_model_gets_card() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        no_model_env();
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) = signup(
            &client,
            &base,
            &format!("onb-nomodel-{run}@example.com"),
            "No Model",
        )
        .await;
        let space = space_of(&pool, &user).await;
        let out = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "onboarding/firstBot",
            json!({}),
        )
        .await;
        let bot_id = out["botId"].as_str().expect("botId").to_owned();

        let runs: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM runs WHERE "botId" = $1"#)
            .bind(&bot_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(runs, 0, "no intro run without a model");
        let thread_id: String = sqlx::query_scalar(r#"SELECT id FROM threads WHERE "botId" = $1"#)
            .bind(&bot_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let messages = thread_messages(&pool, &space, &thread_id).await;
        assert_eq!(messages.len(), 1);
        let blocks = &messages[0].2;
        assert_eq!(blocks[0]["kind"], "choice");
        assert_eq!(blocks[0]["question"], "What do you want me on first?");
        let options = blocks[0]["options"].as_array().unwrap();
        assert_eq!(options.len(), 4);
        assert_eq!(
            options[0],
            json!({ "id": "day", "letter": "A", "label": "Day-to-day work" })
        );
        assert_eq!(options[3]["id"], "everything");
        // The card does not make the chat unread (Q2).
        let unread: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM thread_reads WHERE "threadId" = $1 AND unread"#,
        )
        .bind(&thread_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(unread, 0);
    })
    .await;
}

/// Test 2 (F2/F4): chat history in another own space blocks Chief;
/// an invited member of a botless space gets one; a botful space
/// blocks the next invitee (TS `hasChatHistory` counts the space's
/// rows); the owner's creation lock answers null with 200.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_first_bot_history_and_lock() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        no_model_env();
        std::env::remove_var("AGENT_RUNTIME");
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();

        // Archived bot in another space the person created: history.
        let (a, cookie_a) =
            signup(&client, &base, &format!("onb-hist-{run}@example.com"), "Hist").await;
        let space_a = space_of(&pool, &a).await;
        let org_a = org_of(&pool, &space_a).await;
        let space_a2 = new_space(&pool, &format!("space-a2-{run}"), &org_a, "Second", false, &a).await;
        add_member(&pool, &a, &org_a, &space_a2, "owner", &run).await;
        seed_bot(
            &pool,
            &space_a2,
            &a,
            &SeedBot { id: "bot-arch", name: "Old", spawn_key: None, conversation_mode: "shared", archived: true, thread_seq: 0 },
        )
        .await;
        let out = rpc_ok(&client, &base, &cookie_a, &space_a, "onboarding/firstBot", json!({})).await;
        assert_eq!(out["botId"], Value::Null, "archived bot elsewhere is still history");

        // Invited into a botless space: gets a Chief.
        let (c, _cookie_c) =
            signup(&client, &base, &format!("onb-invite-{run}@example.com"), "Creator").await;
        let space_c = space_of(&pool, &c).await;
        let org_c = org_of(&pool, &space_c).await;
        let (b, cookie_b) =
            signup(&client, &base, &format!("onb-invitee-{run}@example.com"), "Invitee").await;
        add_member(&pool, &b, &org_c, &space_c, "member", &run).await;
        let out = rpc_ok(&client, &base, &cookie_b, &space_c, "onboarding/firstBot", json!({})).await;
        let chief = out["botId"].as_str().expect("invitee in a botless space gets Chief");
        let chief_space: String = sqlx::query_scalar(r#"SELECT "spaceId" FROM bots WHERE id = $1"#)
            .bind(chief)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(chief_space, space_c);

        // The next invitee into the same space finds that Chief (F1);
        // an invitee into a space with a differently-named bot has
        // history and gets null (F2).
        let (d, cookie_d) =
            signup(&client, &base, &format!("onb-invitee2-{run}@example.com"), "Invitee Two").await;
        add_member(&pool, &d, &org_c, &space_c, "member", &run).await;
        let out = rpc_ok(&client, &base, &cookie_d, &space_c, "onboarding/firstBot", json!({})).await;
        assert_eq!(out["botId"], chief, "the space's Chief is found, not recreated");
        let (g, _cookie_g) =
            signup(&client, &base, &format!("onb-full-{run}@example.com"), "Full Space").await;
        let space_g = space_of(&pool, &g).await;
        let org_g = org_of(&pool, &space_g).await;
        seed_bot(
            &pool,
            &space_g,
            &g,
            &SeedBot { id: "bot-other", name: "Other", spawn_key: None, conversation_mode: "shared", archived: false, thread_seq: 0 },
        )
        .await;
        let (h, cookie_h) =
            signup(&client, &base, &format!("onb-full-invitee-{run}@example.com"), "Full Invitee").await;
        add_member(&pool, &h, &org_g, &space_g, "member", &run).await;
        let out = rpc_ok(&client, &base, &cookie_h, &space_g, "onboarding/firstBot", json!({})).await;
        assert_eq!(out["botId"], Value::Null, "a botful space is history even without a Chief");

        // Creation locked by the owner: member gets null with 200;
        // the owner still may.
        let (e, cookie_e) =
            signup(&client, &base, &format!("onb-lock-{run}@example.com"), "Locker").await;
        let space_e = space_of(&pool, &e).await;
        let org_e = org_of(&pool, &space_e).await;
        sqlx::query(
            r#"INSERT INTO space_policies ("spaceId", "membersCreateBots", "restrictTools", "allowedTools", "updatedAt")
               VALUES ($1, false, false, ARRAY[]::text[], now())"#,
        )
        .bind(&space_e)
        .execute(&pool)
        .await
        .unwrap();
        let (f, cookie_f) =
            signup(&client, &base, &format!("onb-locked-{run}@example.com"), "Locked Out").await;
        add_member(&pool, &f, &org_e, &space_e, "member", &run).await;
        let (status, body) = rpc_status(&client, &base, Some(&cookie_f), &space_e, "onboarding/firstBot", json!({})).await;
        assert_eq!(status, 200);
        assert_eq!(body["json"]["botId"], Value::Null, "locked member: no bot, no error");
        let out = rpc_ok(&client, &base, &cookie_e, &space_e, "onboarding/firstBot", json!({})).await;
        assert!(out["botId"].is_string(), "the owner still may create");
    })
    .await;
}

/// Test 4 (G2/G3): the intro prompt in a default space carries the
/// survey lines; in a team space it names the space and drops them.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_intro_prompt_survey_by_space_kind() {
    let url = test_url();
    // SAFETY: gated test owns the process env; plaintext prompts here.
    unsafe {
        set_env(&[
            ("RAKAZO_STORE", "postgres"),
            ("NODE_ENV", "test"),
            ("BETTER_AUTH_SECRET", SECRET),
        ]);
        std::env::remove_var("ENCRYPTION_KEY");
        std::env::remove_var("ENCRYPTION_MASTER_KEYS");
        std::env::remove_var("AGENT_RUNTIME");
        set_env(MODEL_ENV);
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (u, cookie_u) =
            signup(&client, &base, &format!("onb-survey-{run}@example.com"), "Survey User").await;
        let space_u = space_of(&pool, &u).await;
        let _org_u = org_of(&pool, &space_u).await;
        sqlx::query(
            r#"UPDATE spaces SET "isDefault" = true, "createdByUserId" = $2 WHERE id = $1"#,
        )
        .bind(&space_u)
        .bind(&u)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO signup_surveys ("userId", use, "teamSize", reason)
               VALUES ($1, 'work', '5', '  ship faster  ')"#,
        )
        .bind(&u)
        .execute(&pool)
        .await
        .unwrap();
        let out = rpc_ok(&client, &base, &cookie_u, &space_u, "onboarding/firstBot", json!({})).await;
        assert!(out["botId"].is_string());
        let prompt: String = sqlx::query_scalar(
            r#"SELECT t.prompt FROM tasks t JOIN runs r ON r."taskId" = t.id
               WHERE r.trigger = 'created' AND r."userId" = $1"#,
        )
        .bind(&u)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            prompt.starts_with(
                "You were just created. Survey User made you. They signed up for work (team of 5). They said they signed up to: \"ship faster\".\n"
            ),
            "default-space prompt with survey: {prompt}"
        );
        assert!(prompt.contains("Build directly on what they said they signed up for"));
        assert!(!prompt.contains("team space is called"));

        // Team space: space named, survey withheld.
        let (v, cookie_v) =
            signup(&client, &base, &format!("onb-team-{run}@example.com"), "Team User").await;
        let space_v = space_of(&pool, &v).await;
        let org_v = org_of(&pool, &space_v).await;
        sqlx::query(
            r#"INSERT INTO signup_surveys ("userId", use, "teamSize", reason)
               VALUES ($1, 'personal', NULL, 'team thing')"#,
        )
        .bind(&v)
        .execute(&pool)
        .await
        .unwrap();
        let team_space = new_space(&pool, &format!("space-team-{run}"), &org_v, "Survey Team", false, &v).await;
        add_member(&pool, &v, &org_v, &team_space, "owner", &run).await;
        let out = rpc_ok(&client, &base, &cookie_v, &team_space, "onboarding/firstBot", json!({})).await;
        assert!(out["botId"].is_string());
        let prompt: String = sqlx::query_scalar(
            r#"SELECT t.prompt FROM tasks t JOIN runs r ON r."taskId" = t.id
               WHERE r.trigger = 'created' AND r."userId" = $1"#,
        )
        .bind(&v)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            prompt.starts_with(
                "You were just created. Team User made you. Their team space is called \"Survey Team\".\n"
            ),
            "team-space prompt: {prompt}"
        );
        assert!(!prompt.contains("They signed up"), "no survey leak into the team space");
        assert!(!prompt.contains("Build directly"));
    })
    .await;
}

/// Test 5+S1: concurrent promptFocus posts one card and the chat
/// stays read; a user message blocks later cards; start names the
/// oldest bot.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_prompt_focus_concurrent_and_start() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        no_model_env();
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (u, cookie) = signup(
            &client,
            &base,
            &format!("onb-focus-{run}@example.com"),
            "Focus",
        )
        .await;
        let space = space_of(&pool, &u).await;
        seed_bot(
            &pool,
            &space,
            &u,
            &SeedBot {
                id: "bot-old",
                name: "Old",
                spawn_key: None,
                conversation_mode: "shared",
                archived: false,
                thread_seq: 0,
            },
        )
        .await;
        seed_bot(
            &pool,
            &space,
            &u,
            &SeedBot {
                id: "bot-new",
                name: "New",
                spawn_key: None,
                conversation_mode: "shared",
                archived: false,
                thread_seq: 1,
            },
        )
        .await;
        sqlx::query(
            r#"UPDATE bots SET "createdAt" = now() - interval '2 days' WHERE id = 'bot-old'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"UPDATE bots SET "createdAt" = now() - interval '1 day' WHERE id = 'bot-new'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_message(
            &pool,
            "msg-u1",
            "thread-bot-new",
            0,
            "user",
            &json!([{ "kind": "text", "text": "hi" }]),
            None,
            None,
            Some(&u),
        )
        .await;

        let start_old = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "onboarding/start",
            json!({ "botId": "bot-old" }),
        )
        .await;
        assert_eq!(start_old, json!({ "ok": true, "firstBot": true }));
        let start_new = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "onboarding/start",
            json!({ "botId": "bot-new" }),
        )
        .await;
        assert_eq!(start_new, json!({ "ok": true, "firstBot": false }));

        let (one, two) = tokio::join!(
            rpc(
                &client,
                &base,
                Some(&cookie),
                Some(&space),
                "onboarding/promptFocus",
                json!({ "botId": "bot-old" })
            ),
            rpc(
                &client,
                &base,
                Some(&cookie),
                Some(&space),
                "onboarding/promptFocus",
                json!({ "botId": "bot-old" })
            ),
        );
        assert_eq!(one.status(), 200);
        assert_eq!(two.status(), 200);
        let messages = thread_messages(&pool, &space, "thread-bot-old").await;
        assert_eq!(messages.len(), 1, "concurrent calls post one card");
        assert_eq!(messages[0].2[0]["kind"], "choice");
        let unread: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM thread_reads WHERE "threadId" = 'thread-bot-old' AND unread"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(unread, 0, "the card leaves the chat read");

        // A person's message blocks the card for the other bot.
        rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "onboarding/promptFocus",
            json!({ "botId": "bot-new" }),
        )
        .await;
        let messages = thread_messages(&pool, &space, "thread-bot-new").await;
        assert_eq!(messages.len(), 1, "only the seeded user message");
        assert_eq!(messages[0].1, "user");

        // Unknown bot: the shared 404.
        let (status, _) = rpc_status(
            &client,
            &base,
            Some(&cookie),
            &space,
            "onboarding/start",
            json!({ "botId": "bot-missing" }),
        )
        .await;
        assert_eq!(status, 404);
    })
    .await;
}

/// Test 7+C5: unknown option is the 404 and leaves the card; dismiss
/// marks `_dismissed` and posts nothing; a choose with the empty
/// catalog posts the Got-it and the no-cards question (C3/C5), the
/// second choose posts nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_choose_unknown_dismiss_and_no_cards() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        no_model_env();
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (u, cookie) =
            signup(&client, &base, &format!("onb-choose-{run}@example.com"), "Chooser").await;
        let space = space_of(&pool, &u).await;
        seed_bot(&pool, &space, &u, &SeedBot { id: "bot-c1", name: "One", spawn_key: None, conversation_mode: "shared", archived: false, thread_seq: 0 }).await;
        seed_bot(&pool, &space, &u, &SeedBot { id: "bot-c2", name: "Two", spawn_key: None, conversation_mode: "shared", archived: false, thread_seq: 0 }).await;
        rpc_ok(&client, &base, &cookie, &space, "onboarding/promptFocus", json!({ "botId": "bot-c1" })).await;
        rpc_ok(&client, &base, &cookie, &space, "onboarding/promptFocus", json!({ "botId": "bot-c2" })).await;

        let (status, _) = rpc_status(&client, &base, Some(&cookie), &space, "onboarding/choose", json!({ "botId": "bot-c1", "optionId": "nope" })).await;
        assert_eq!(status, 404, "unknown option is the unknown-id 404");
        let messages = thread_messages(&pool, &space, "thread-bot-c1").await;
        assert_eq!(messages.len(), 1);
        assert!(messages[0].2[0].get("answerId").is_none(), "card untouched");

        rpc_ok(&client, &base, &cookie, &space, "onboarding/dismissFocus", json!({ "botId": "bot-c1" })).await;
        let messages = thread_messages(&pool, &space, "thread-bot-c1").await;
        assert_eq!(messages.len(), 1, "dismiss posts nothing");
        assert_eq!(messages[0].2[0]["answerId"], "_dismissed");

        rpc_ok(&client, &base, &cookie, &space, "onboarding/choose", json!({ "botId": "bot-c2", "optionId": "day" })).await;
        let messages = thread_messages(&pool, &space, "thread-bot-c2").await;
        assert_eq!(messages.len(), 3, "answered card, Got it, no-cards question");
        assert_eq!(messages[0].2[0]["answerId"], "day");
        assert_eq!(
            blocks_text(&messages[1].2),
            vec!["Got it. Slack, calendar, and email. I’ll see what’s already connected so I don’t make you set something up twice.".to_owned()]
        );
        assert_eq!(
            blocks_text(&messages[2].2),
            vec!["What would you like to work on first?".to_owned()]
        );
        let events: Vec<String> = sqlx::query_scalar(
            r#"SELECT type FROM events WHERE "threadId" = 'thread-bot-c2' ORDER BY seq ASC"#,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            events,
            vec![
                "thread.message.created",
                "thread.message.updated",
                "thread.message.created",
                "thread.message.created"
            ]
        );
        // The no-cards message makes the chat unread for the member (C6 kin).
        let mine: Option<Option<bool>> = sqlx::query_scalar(
            r#"SELECT unread FROM thread_reads WHERE "threadId" = 'thread-bot-c2' AND "userId" = $1"#,
        )
        .bind(&u)
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(mine, Some(Some(true)));

        rpc_ok(&client, &base, &cookie, &space, "onboarding/choose", json!({ "botId": "bot-c2", "optionId": "day" })).await;
        let messages = thread_messages(&pool, &space, "thread-bot-c2").await;
        assert_eq!(messages.len(), 3, "a second choose posts nothing");
    })
    .await;
}

/// Test 11+A3+A8: an MCP-preset card flips when the preset is
/// connected for the person, unknown entries in the same message
/// survive untouched, and a preset without a saved credential (or an
/// unknown preset) writes nothing. No run on the message, so no
/// follow-up starts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_app_connected_preset() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        no_model_env();
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (u, cookie) =
            signup(&client, &base, &format!("onb-preset-{run}@example.com"), "Preset").await;
        let space = space_of(&pool, &u).await;
        seed_bot(&pool, &space, &u, &SeedBot { id: "bot-p1", name: "Preset Bot", spawn_key: None, conversation_mode: "shared", archived: false, thread_seq: 1 }).await;
        let card = |provider: &str| {
            json!({
                "kind": "app_connect", "connectorId": "mcp_preset", "provider": provider,
                "name": provider, "description": "d", "logo": null, "status": "pending"
            })
        };
        seed_message(
            &pool,
            "msg-card",
            "thread-bot-p1",
            0,
            "bot",
            &json!([
                card("slack"),
                { "kind": "mystery_future", "x": 1 },
                { "noKind": true },
                42,
            ]),
            Some("bot-p1"),
            None,
            None,
        )
        .await;
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext, "createdAt")
               VALUES ('secret-inst', $1, $2, 'credential', 'sealed', now())"#,
        )
        .bind(&u)
        .bind(&space)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO capability_installs (id, "spaceId", "userId", kind, name, source, "secretId", "createdAt")
               VALUES ('install-slack', $1, $2, 'mcp', 'Slack', 'https://mcp.slack.com/mcp', 'secret-inst', now())"#,
        )
        .bind(&space)
        .bind(&u)
        .execute(&pool)
        .await
        .unwrap();
        // An uncredentialed install at the Notion preset endpoint.
        sqlx::query(
            r#"INSERT INTO capability_installs (id, "spaceId", "userId", kind, name, source, "createdAt")
               VALUES ('install-notion', $1, $2, 'mcp', 'Notion', 'https://mcp.notion.com/mcp', now())"#,
        )
        .bind(&space)
        .bind(&u)
        .execute(&pool)
        .await
        .unwrap();
        seed_message(
            &pool,
            "msg-card2",
            "thread-bot-p1",
            1,
            "bot",
            &json!([card("notion")]),
            Some("bot-p1"),
            None,
            None,
        )
        .await;

        // Unknown preset: nothing written, still 200.
        rpc_ok(&client, &base, &cookie, &space, "onboarding/appConnected", json!({ "botId": "bot-p1", "provider": "nopepreset", "connectorId": "mcp_preset" })).await;
        // Uncredentialed preset: nothing written.
        rpc_ok(&client, &base, &cookie, &space, "onboarding/appConnected", json!({ "botId": "bot-p1", "provider": "notion", "connectorId": "mcp_preset" })).await;
        let messages = thread_messages(&pool, &space, "thread-bot-p1").await;
        assert_eq!(messages[1].2[0]["status"], "pending", "uncredentialed preset stays pending");

        // Connected preset (provider case varies): the card flips.
        rpc_ok(&client, &base, &cookie, &space, "onboarding/appConnected", json!({ "botId": "bot-p1", "provider": "Slack", "connectorId": "mcp_preset" })).await;
        let messages = thread_messages(&pool, &space, "thread-bot-p1").await;
        let blocks = messages[0].2.as_array().unwrap();
        assert_eq!(blocks[0]["status"], "connected");
        assert_eq!(blocks[1], json!({ "kind": "mystery_future", "x": 1 }), "unknown kind preserved");
        assert_eq!(blocks[2], json!({ "noKind": true }), "kindless entry preserved");
        assert_eq!(blocks[3], 42, "non-object entry preserved");
        let runs: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM runs WHERE "botId" = 'bot-p1'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(runs, 0, "no run on the message, no follow-up");
    })
    .await;
}

/// Test 12 (A1): another member's private chat as `threadId` is the
/// 404; signed out is the guard's 401.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_private_thread_visibility() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        no_model_env();
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, _cookie_owner) =
            signup(&client, &base, &format!("onb-owner-{run}@example.com"), "Owner").await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        seed_bot(&pool, &space, &owner, &SeedBot { id: "bot-priv", name: "Priv", spawn_key: None, conversation_mode: "private", archived: false, thread_seq: 0 }).await;
        seed_bot(&pool, &space, &owner, &SeedBot { id: "bot-shared", name: "Shared", spawn_key: None, conversation_mode: "shared", archived: false, thread_seq: 0 }).await;
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "memberBotId", "memberUserId", "userId", "createdAt")
               VALUES ('thread-member', $1, 'bot-priv', $2, $2, now())"#,
        )
        .bind(&space)
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();
        let (other, cookie_other) =
            signup(&client, &base, &format!("onb-other-{run}@example.com"), "Other").await;
        add_member(&pool, &other, &org, &space, "member", &run).await;

        let (status, _) = rpc_status(
            &client,
            &base,
            Some(&cookie_other),
            &space,
            "onboarding/appConnected",
            json!({ "botId": "bot-shared", "provider": "slack", "threadId": "thread-member" }),
        )
        .await;
        assert_eq!(status, 404, "another member's private chat is not visible");

        let (status, _) = rpc_status(
            &client,
            &base,
            None,
            &space,
            "onboarding/appConnected",
            json!({ "botId": "bot-shared", "provider": "slack" }),
        )
        .await;
        assert_eq!(status, 401, "signed out is refused by the guard");
    })
    .await;
}
