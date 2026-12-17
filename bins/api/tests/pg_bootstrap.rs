//! ACC-26 gated PG acceptance: `bootstrap` first load —
//! part composition, requested-bot pick, other-space bot
//! and group pointers, archived avatar rewrite, paused
//! refusal before reads, bad input and unauthenticated.

use serde_json::{Value, json};
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-bootstrap-test-secret-32chars!!";
const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
];
const PICTURE: &str = "data:image/png;base64,iVBORw0KGgo=";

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

/// Sign up over HTTP; returns (user id, cookie).
async fn signup(client: &reqwest::Client, base: &str, email: &str) -> (String, String) {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Pg Boot"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-up over PG");
    let body = res.json::<Value>().await.unwrap();
    let token = body["token"].as_str().unwrap().to_owned();
    let user_id = body["user"]["id"].as_str().unwrap().to_owned();
    (user_id, format!("better-auth.session_token={token}"))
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

async fn add_member(pool: &PgPool, user_id: &str, org: &str, space: &str, run: &str) {
    sqlx::query(
        r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'member', now())
           ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("member-{user_id}-{run}"))
    .bind(org)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "space_members" (id, "spaceId", "organizationId", "userId", "createdAt")
           VALUES ($1, $2, $3, $4, now())
           ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("sm-{user_id}-{run}"))
    .bind(space)
    .bind(org)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
}

/// A second space for the user (fresh org), returned by id.
async fn second_space(pool: &PgPool, user_id: &str, run: &str) -> String {
    let org = format!("org_second_{run}");
    let space = format!("space_second_{run}");
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, 'Org2', now())"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO "spaces" (id, "organizationId", name) VALUES ($1, $2, 'Space2')"#)
        .bind(&space)
        .bind(&org)
        .execute(pool)
        .await
        .unwrap();
    add_member(pool, user_id, &org, &space, run).await;
    space
}

async fn add_bot(
    pool: &PgPool,
    space: &str,
    owner: &str,
    name: &str,
    color: &str,
    archived: bool,
) -> String {
    let bot = format!("bot_{name}_{}", nonce()).replace('-', "_");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "archivedAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'shared', $6::timestamp, now(), now())"#,
    )
    .bind(&bot)
    .bind(space)
    .bind(owner)
    .bind(name)
    .bind(color)
    .bind(if archived {
        Some("2026-01-01 00:00:00")
    } else {
        None
    })
    .execute(pool)
    .await
    .unwrap();
    bot
}

async fn add_thread(pool: &PgPool, space: &str, user: &str, bot: &str) -> String {
    let thread = format!("thread_{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&thread)
    .bind(space)
    .bind(user)
    .bind(bot)
    .execute(pool)
    .await
    .unwrap();
    thread
}

async fn add_group(pool: &PgPool, space: &str, user: &str, name: &str) -> String {
    let group = format!("group_{name}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, pinned, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, false, now(), now())"#,
    )
    .bind(&group)
    .bind(space)
    .bind(user)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    group
}

async fn add_group_member(pool: &PgPool, group: &str, bot: &str, index: i64) {
    sqlx::query(
        r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt")
           VALUES ($1, $2, $3, now() + ($4 || ' seconds')::interval)"#,
    )
    .bind(format!("gm-{group}-{index}-{}", nonce()))
    .bind(group)
    .bind(bot)
    .bind(index.to_string())
    .execute(pool)
    .await
    .unwrap();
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
        .json(&json!({"json": input}));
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
    space: Option<&str>,
    procedure: &str,
    input: Value,
) -> Value {
    let res = rpc(client, base, Some(cookie), space, procedure, input).await;
    let status = res.status();
    let body = res.text().await.unwrap();
    assert_eq!(status, 200, "{procedure} over PG: {body}");
    serde_json::from_str::<Value>(&body).unwrap()["json"].clone()
}

async fn bootstrap(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: &str,
    input: Value,
) -> Value {
    rpc_ok(client, base, cookie, Some(space), "bootstrap", input).await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bootstrap_empty_roster() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let email = format!("acc26-empty-{run}@example.com");
        let (user_id, cookie) = signup(&client, &base, &email).await;
        let space = space_of(&pool, &user_id).await;

        let out = bootstrap(&client, &base, &cookie, &space, json!({})).await;
        assert_eq!(out["me"]["userId"], user_id);
        assert_eq!(out["me"]["spaceId"], space);
        assert_eq!(out["bots"], json!([]));
        assert_eq!(out["thread"], Value::Null);
        assert_eq!(out["routines"], json!([]));
        assert_eq!(out["archivedBots"], json!([]));
        assert_eq!(out["archivedGroups"], json!([]));
        let spaces = out["spaces"].as_array().expect("spaces array");
        assert!(
            spaces.iter().any(|s| s["id"] == space),
            "current space listed: {out}"
        );
        assert!(out.get("botSpaceId").is_none(), "no bot pointer: {out}");
        assert!(out.get("groupSpaceId").is_none(), "no group pointer: {out}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bootstrap_bot_thread_and_routines() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let email = format!("acc26-bot-{run}@example.com");
        let (user_id, cookie) = signup(&client, &base, &email).await;
        let space = space_of(&pool, &user_id).await;
        let bot = add_bot(&pool, &space, &user_id, "alpha", "#101010", false).await;
        let thread = add_thread(&pool, &space, &user_id, &bot).await;
        let routine = format!("routine_{run}");
        sqlx::query(
            r#"INSERT INTO routines
               (id, "spaceId", "botId", "userId", name, prompt, crons, timezone, active, notify,
                "inChat", "eventFilters", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, 'Daily', 'ping me', ARRAY['0 9 * * *'],
                'UTC', true, true, false, '{}'::jsonb, now(), now())"#,
        )
        .bind(&routine)
        .bind(&space)
        .bind(&bot)
        .bind(&user_id)
        .execute(&pool)
        .await
        .unwrap();

        let out = bootstrap(&client, &base, &cookie, &space, json!({})).await;
        let bots = out["bots"].as_array().expect("bots array");
        assert!(bots.iter().any(|b| b["id"] == bot), "bot listed: {out}");
        assert_eq!(out["thread"]["threadId"], thread, "snapshot thread: {out}");
        let routines = out["routines"].as_array().expect("routines array");
        assert_eq!(routines.len(), 1, "one routine: {out}");
        assert_eq!(routines[0]["id"], routine);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bootstrap_requested_bot_wins() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let email = format!("acc26-req-{run}@example.com");
        let (user_id, cookie) = signup(&client, &base, &email).await;
        let space = space_of(&pool, &user_id).await;
        let first = add_bot(&pool, &space, &user_id, "first", "#101010", false).await;
        let _first_thread = add_thread(&pool, &space, &user_id, &first).await;
        let second = add_bot(&pool, &space, &user_id, "second", "#202020", false).await;
        let second_thread = add_thread(&pool, &space, &user_id, &second).await;

        let out = bootstrap(
            &client,
            &base,
            &cookie,
            &space,
            json!({"botId": second}),
        )
        .await;
        assert_eq!(
            out["thread"]["threadId"], second_thread,
            "requested bot's thread: {out}"
        );
        assert!(out.get("botSpaceId").is_none(), "present bot: no pointer");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bootstrap_other_space_bot_and_group() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let email = format!("acc26-other-{run}@example.com");
        let (user_id, cookie) = signup(&client, &base, &email).await;
        let space = space_of(&pool, &user_id).await;
        let home_bot = add_bot(&pool, &space, &user_id, "home", "#101010", false).await;
        let home_thread = add_thread(&pool, &space, &user_id, &home_bot).await;

        let other = second_space(&pool, &user_id, &run).await;
        let other_bot = add_bot(&pool, &other, &user_id, "away", "#303030", false).await;
        let _ = add_thread(&pool, &other, &user_id, &other_bot).await;

        let out = bootstrap(
            &client,
            &base,
            &cookie,
            &space,
            json!({"botId": other_bot}),
        )
        .await;
        assert_eq!(out["botSpaceId"], other, "bot pointer: {out}");
        assert_eq!(
            out["thread"]["threadId"], home_thread,
            "current space thread loads: {out}"
        );

        // Unknown bot: no pointer, current thread still loads.
        let out = bootstrap(
            &client,
            &base,
            &cookie,
            &space,
            json!({"botId": format!("bot_missing_{run}")}),
        )
        .await;
        assert!(out.get("botSpaceId").is_none(), "unknown bot: {out}");
        assert_eq!(out["thread"]["threadId"], home_thread);

        // Group with two active member bots in the other space.
        let group = add_group(&pool, &other, &user_id, "team").await;
        let member_a = add_bot(&pool, &other, &user_id, "membera", "#101010", false).await;
        let member_b = add_bot(&pool, &other, &user_id, "memberb", "#202020", false).await;
        add_group_member(&pool, &group, &member_a, 1).await;
        add_group_member(&pool, &group, &member_b, 2).await;
        let out = bootstrap(
            &client,
            &base,
            &cookie,
            &space,
            json!({"groupId": group}),
        )
        .await;
        assert_eq!(out["groupSpaceId"], other, "group pointer: {out}");

        // Thin group (one active member) reads as archived: no pointer.
        let thin = add_group(&pool, &other, &user_id, "thin").await;
        add_group_member(&pool, &thin, &member_a, 1).await;
        let out = bootstrap(
            &client,
            &base,
            &cookie,
            &space,
            json!({"groupId": thin}),
        )
        .await;
        assert!(out.get("groupSpaceId").is_none(), "thin group: {out}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bootstrap_archived_avatar_rewrite() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let email = format!("acc26-arch-{run}@example.com");
        let (user_id, cookie) = signup(&client, &base, &email).await;
        let space = space_of(&pool, &user_id).await;
        let pic_bot = add_bot(&pool, &space, &user_id, "pic", PICTURE, true).await;
        let _ = add_thread(&pool, &space, &user_id, &pic_bot).await;
        let plain_bot = add_bot(&pool, &space, &user_id, "plain", "#abcdef", true).await;
        let _ = add_thread(&pool, &space, &user_id, &plain_bot).await;

        let out = bootstrap(&client, &base, &cookie, &space, json!({})).await;
        let archived = out["archivedBots"].as_array().expect("archived array");
        assert_eq!(archived.len(), 2, "two archived bots: {out}");
        let pic = archived
            .iter()
            .find(|b| b["id"] == pic_bot)
            .expect("picture bot archived");
        let color = pic["color"].as_str().expect("color string");
        assert!(
            color.starts_with(&format!("/api/v1/bot-avatars/{space}/{pic_bot}/")),
            "picture color rewritten: {color}"
        );
        let plain = archived
            .iter()
            .find(|b| b["id"] == plain_bot)
            .expect("plain bot archived");
        assert_eq!(plain["color"], "#abcdef", "plain color untouched");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bootstrap_paused_refuses_before_reads() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let email = format!("acc26-paused-{run}@example.com");
        let (user_id, cookie) = signup(&client, &base, &email).await;
        let space = space_of(&pool, &user_id).await;
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&space)
            .execute(&pool)
            .await
            .unwrap();

        let res = rpc(
            &client,
            &base,
            Some(&cookie),
            Some(&space),
            "bootstrap",
            json!({}),
        )
        .await;
        assert_eq!(res.status(), 403, "paused bootstrap refused");
        let body = res.json::<Value>().await.unwrap();
        let code = body["json"]["code"].as_str().or(body["code"].as_str());
        assert_eq!(code, Some("SPACE_PAUSED"), "{body}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bootstrap_bad_input_and_unauthenticated() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let email = format!("acc26-bad-{run}@example.com");
        let (user_id, cookie) = signup(&client, &base, &email).await;
        let space = space_of(&pool, &user_id).await;

        let res = rpc(
            &client,
            &base,
            Some(&cookie),
            Some(&space),
            "bootstrap",
            json!({"botId": 42}),
        )
        .await;
        assert_eq!(res.status(), 400, "botId must be a string id");

        let res = rpc(&client, &base, None, Some(&space), "bootstrap", json!({})).await;
        assert_eq!(res.status(), 401, "signed-out bootstrap refused");
    })
    .await;
}
