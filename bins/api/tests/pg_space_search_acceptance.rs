//! ACC-11 gated PG acceptance over HTTP: space search (Q1-Q17).

use std::sync::Arc;

use chrono::NaiveDateTime;
use rakazo_auth::content_crypto::{ContentLocation, DataKey};
use rakazo_auth::content_rows::{ContentKeyRing, message_search_tokens, seal_message_blocks};
use serde_json::{Value, json};
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-space-search-secret!!!!";
const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
    ("ENCRYPTION_KEY", "test-encryption-key-for-search-tests"),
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

async fn signup(client: &reqwest::Client, base: &str, email: &str) -> (String, String) {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(
            &json!({ "email": email, "password": "correct horse battery", "name": "Search User" }),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-up over PG");
    let body = res.json::<Value>().await.unwrap();
    (
        body["user"]["id"].as_str().unwrap().to_owned(),
        format!(
            "better-auth.session_token={}",
            body["token"].as_str().unwrap()
        ),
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

async fn add_member(pool: &PgPool, org: &str, user: &str, id: &str) {
    // The member trigger joins the org's default space (the owner's
    // personal space) with this role.
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'member', now())"#,
    )
    .bind(format!("orgmember-{id}"))
    .bind(org)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

async fn rpc(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: &str,
    procedure: &str,
    input: Value,
) -> reqwest::Response {
    client
        .post(format!("{base}/rpc/{procedure}"))
        .header("cookie", cookie)
        .header("x-rakazo-space-id", space)
        .json(&json!({ "json": input }))
        .send()
        .await
        .unwrap()
}

async fn rpc_ok(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: &str,
    procedure: &str,
    input: Value,
) -> Value {
    let res = rpc(client, base, cookie, space, procedure, input).await;
    let status = res.status();
    let text = res.text().await.unwrap();
    assert_eq!(status, 200, "{procedure} over PG: {text}");
    serde_json::from_str::<Value>(&text).unwrap()["json"].clone()
}

async fn search(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: &str,
    q: &str,
) -> Vec<Value> {
    let out = rpc_ok(
        client,
        base,
        cookie,
        space,
        "search/query",
        json!({ "q": q }),
    )
    .await;
    out["hits"].as_array().expect("hits array").clone()
}

#[allow(clippy::too_many_arguments)]
async fn seed_bot(
    pool: &PgPool,
    space: &str,
    user: &str,
    id: &str,
    name: &str,
    description: &str,
    mode: &str,
    archived: bool,
) {
    let archived_at: Option<NaiveDateTime> = archived.then(|| chrono::Utc::now().naive_utc());
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, description, color,
                             "conversationMode", "archivedAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'blue', $6, $7, now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(name)
    .bind(description)
    .bind(mode)
    .bind(archived_at)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_thread(
    pool: &PgPool,
    space: &str,
    id: &str,
    bot_id: Option<&str>,
    member_bot_id: Option<&str>,
    member_user_id: Option<&str>,
    group_id: Option<&str>,
    user: &str,
) {
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "memberBotId", "memberUserId", "groupId", "userId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(bot_id)
    .bind(member_bot_id)
    .bind(member_user_id)
    .bind(group_id)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_group(
    pool: &PgPool,
    space: &str,
    user: &str,
    id: &str,
    name: &str,
    archived: bool,
    members: &[&str],
    tag: &str,
) {
    let archived_at: Option<NaiveDateTime> = archived.then(|| chrono::Utc::now().naive_utc());
    sqlx::query(
        r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "archivedAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(name)
    .bind(archived_at)
    .execute(pool)
    .await
    .unwrap();
    for (index, bot_id) in members.iter().enumerate() {
        sqlx::query(
            r#"INSERT INTO chat_group_members (id, "groupId", "botId") VALUES ($1, $2, $3)"#,
        )
        .bind(format!("gm-{tag}-{index}"))
        .bind(id)
        .bind(bot_id)
        .execute(pool)
        .await
        .unwrap();
    }
}

#[allow(clippy::too_many_arguments)]
async fn seed_message(
    pool: &PgPool,
    thread: &str,
    id: &str,
    seq: i32,
    text: &str,
    author: &str,
    created_minutes_ago: i64,
) {
    let blocks = json!([{ "kind": "text", "text": text }]);
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "authorUserId", "createdAt")
           VALUES ($1, $2, $3, 'user', $4, $5, clock_timestamp() - make_interval(mins => $6))"#,
    )
    .bind(id)
    .bind(thread)
    .bind(seq)
    .bind(blocks)
    .bind(author)
    .bind(created_minutes_ago as i32)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_artifact(
    pool: &PgPool,
    space: &str,
    user: &str,
    id: &str,
    bot_id: Option<&str>,
    group_id: Option<&str>,
    member_user_id: Option<&str>,
    name: &str,
    mime: &str,
    size: i32,
) {
    sqlx::query(
        r#"INSERT INTO artifacts (id, "spaceId", "botId", "groupId", "userId", name,
                                  "mimeType", size, hash, "storageKey", "memberUserId")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)"#,
    )
    .bind(id)
    .bind(space)
    .bind(bot_id)
    .bind(group_id)
    .bind(user)
    .bind(name)
    .bind(mime)
    .bind(size)
    .bind(format!("hash-{id}"))
    .bind(format!("key-{id}"))
    .bind(member_user_id)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_routine(
    pool: &PgPool,
    space: &str,
    user: &str,
    id: &str,
    bot_id: &str,
    member_user_id: Option<&str>,
    thread_id: &str,
    name: &str,
    prompt: &str,
) {
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", "memberUserId", "threadId",
                                 name, prompt, "updatedAt", crons)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now(), '{}')"#,
    )
    .bind(id)
    .bind(space)
    .bind(bot_id)
    .bind(user)
    .bind(member_user_id)
    .bind(thread_id)
    .bind(name)
    .bind(prompt)
    .execute(pool)
    .await
    .unwrap();
}

fn test_ring() -> Arc<ContentKeyRing> {
    Arc::new(ContentKeyRing::from_process_env().expect("ENCRYPTION_KEY set by BASE_ENV"))
}

async fn ensure_v1(pool: &PgPool, ring: &ContentKeyRing, space: &str) -> DataKey {
    rakazo_db::space_keys::ensure_current_key(pool, ring, space)
        .await
        .expect("ensure v1 key")
        .expect("space key")
}

async fn mint_v2(pool: &PgPool, ring: &ContentKeyRing, space: &str) -> DataKey {
    let id = format!("key_{space}_2");
    let (key, master_id, wrapped) = ring.mint_space_key(&id, space, 2);
    sqlx::query(
        r#"INSERT INTO "space_keys" ("id", "spaceId", "version", "masterKeyId", "wrappedKey")
           VALUES ($1, $2, 2, $3, $4) ON CONFLICT DO NOTHING"#,
    )
    .bind(&id)
    .bind(space)
    .bind(&master_id)
    .bind(&wrapped)
    .execute(pool)
    .await
    .unwrap();
    key
}

#[allow(clippy::too_many_arguments)]
async fn seed_sealed_message(
    pool: &PgPool,
    key: &DataKey,
    space: &str,
    thread: &str,
    id: &str,
    seq: i32,
    text: &str,
    author: &str,
    created_minutes_ago: i64,
) {
    let blocks = json!([{ "kind": "text", "text": text }]);
    let location = ContentLocation {
        table: "messages".to_owned(),
        column: "blocks".to_owned(),
        row_id: id.to_owned(),
        owner: thread.to_owned(),
    };
    let sealed = seal_message_blocks(key, &location, &blocks);
    let tokens = message_search_tokens(key, &blocks, None);
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "searchTokens", "authorUserId", "createdAt")
           VALUES ($1, $2, $3, 'user', $4, $5, $6, clock_timestamp() - make_interval(mins => $7))"#,
    )
    .bind(id)
    .bind(thread)
    .bind(seq)
    .bind(sealed)
    .bind(tokens)
    .bind(author)
    .bind(created_minutes_ago as i32)
    .execute(pool)
    .await
    .unwrap();
    let _ = space;
}

/// Test 1 (Q3-Q9, Q13, Q17): six hits in step order, literal JSON,
/// stable across a restart.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_six_hits_in_order() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("search-six-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let bot = format!("bot-quartz-{run}");
        let helper = format!("bot-helper-{run}");
        let group = format!("group-quartz-{run}");
        seed_bot(
            &pool,
            &space,
            &owner,
            &bot,
            "Quartz Scout",
            "Finds quartz crystals",
            "shared",
            false,
        )
        .await;
        seed_bot(
            &pool, &space, &owner, &helper, "Helper", "", "shared", false,
        )
        .await;
        let bot_thread = format!("thread-bot-{run}");
        seed_thread(
            &pool,
            &space,
            &bot_thread,
            Some(&bot),
            None,
            None,
            None,
            &owner,
        )
        .await;
        seed_group(
            &pool,
            &space,
            &owner,
            &group,
            "Quartz Club",
            false,
            &[&bot, &helper],
            &run,
        )
        .await;
        let group_thread = format!("thread-group-{run}");
        seed_thread(
            &pool,
            &space,
            &group_thread,
            None,
            None,
            None,
            Some(&group),
            &owner,
        )
        .await;

        let artifact = format!("artifact-file-{run}");
        seed_artifact(
            &pool,
            &space,
            &owner,
            &artifact,
            Some(&bot),
            None,
            None,
            "Quartz notes.txt",
            "text/plain",
            42,
        )
        .await;
        let naming_msg = format!("msg-naming-{run}");
        seed_message(
            &pool,
            &bot_thread,
            &naming_msg,
            0,
            &format!("Here is {artifact} for you"),
            &owner,
            30,
        )
        .await;
        let routine = format!("routine-quartz-{run}");
        seed_routine(
            &pool,
            &space,
            &owner,
            &routine,
            &bot,
            None,
            &bot_thread,
            "Daily Quartz digest",
            "Summarize Quartz news",
        )
        .await;
        let msg = format!("msg-quartz-{run}");
        seed_message(
            &pool,
            &bot_thread,
            &msg,
            1,
            "The Quartz vein: https://example.com/quartz-map",
            &owner,
            20,
        )
        .await;

        let hits = search(&client, &base, &cookie, &space, "Quartz").await;
        let expected = json!([
            { "kind": "conversation", "botId": bot, "botName": "Quartz Scout",
              "title": "Quartz Scout", "snippet": "Finds quartz crystals" },
            { "kind": "conversation", "groupId": group, "groupName": "Quartz Club",
              "title": "Quartz Club", "snippet": "Quartz Club" },
            { "kind": "file", "botId": bot, "botName": "Quartz Scout",
              "title": "Quartz notes.txt", "snippet": "text/plain, 42 bytes",
              "artifactId": artifact, "messageId": naming_msg, "seq": 0 },
            { "kind": "routine", "botId": bot, "botName": "Quartz Scout",
              "title": "Daily Quartz digest", "snippet": "Summarize Quartz news",
              "routineId": routine },
            { "kind": "message", "botId": bot, "botName": "Quartz Scout",
              "title": "Quartz Scout",
              "snippet": "The Quartz vein: https://example.com/quartz-map",
              "messageId": msg, "seq": 1 },
            { "kind": "link", "botId": bot, "botName": "Quartz Scout",
              "title": "https://example.com/quartz-map",
              "snippet": "The Quartz vein: https://example.com/quartz-map",
              "messageId": msg, "seq": 1, "url": "https://example.com/quartz-map" },
        ]);
        assert_eq!(Value::Array(hits.clone()), expected);

        // Again after a restart (fresh router over the same pool).
        let base2 = serve(&url, &pool).await;
        let hits2 = search(&client, &base2, &cookie, &space, "Quartz").await;
        assert_eq!(Value::Array(hits2), expected);
    })
    .await;
}

/// Test 2 (Q11): encrypted and plain messages mixed; after a key
/// change, messages of both key versions are found.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_key_versions() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("search-keys-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let bot = format!("bot-keys-{run}");
        seed_bot(&pool, &space, &owner, &bot, "Scout", "", "shared", false).await;
        let thread = format!("thread-keys-{run}");
        seed_thread(&pool, &space, &thread, Some(&bot), None, None, None, &owner).await;

        let ring = test_ring();
        let v1 = ensure_v1(&pool, &ring, &space).await;
        let msg_a = format!("msg-a-{run}");
        let msg_b = format!("msg-b-{run}");
        let msg_c = format!("msg-c-{run}");
        seed_sealed_message(
            &pool,
            &v1,
            &space,
            &thread,
            &msg_a,
            0,
            "alpha quartz sealed one",
            &owner,
            30,
        )
        .await;
        seed_message(
            &pool,
            &thread,
            &msg_b,
            1,
            "beta quartz plain two",
            &owner,
            20,
        )
        .await;

        let hits = search(&client, &base, &cookie, &space, "quartz").await;
        let ids: Vec<&str> = hits
            .iter()
            .map(|h| h["messageId"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [msg_b.as_str(), msg_a.as_str()],
            "plain and v1, newest first"
        );

        let v2 = mint_v2(&pool, &ring, &space).await;
        seed_sealed_message(
            &pool,
            &v2,
            &space,
            &thread,
            &msg_c,
            2,
            "gamma quartz sealed three",
            &owner,
            10,
        )
        .await;
        let hits = search(&client, &base, &cookie, &space, "quartz").await;
        let ids: Vec<&str> = hits
            .iter()
            .map(|h| h["messageId"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [msg_c.as_str(), msg_b.as_str(), msg_a.as_str()],
            "both key versions"
        );
        assert_eq!(hits[0]["snippet"], "gamma quartz sealed three");
    })
    .await;
}

/// Test 3 (Q11, Q12): a one-letter query (too short for prefix
/// tokens) and a two-character Chinese query in mid-sentence.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_short_and_pair_queries() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("search-short-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let bot = format!("bot-short-{run}");
        seed_bot(&pool, &space, &owner, &bot, "Scout", "", "shared", false).await;
        let thread = format!("thread-short-{run}");
        seed_thread(&pool, &space, &thread, Some(&bot), None, None, None, &owner).await;

        let ring = test_ring();
        let v1 = ensure_v1(&pool, &ring, &space).await;
        let sealed_x = format!("msg-x-{run}");
        let plain_x = format!("msg-px-{run}");
        seed_sealed_message(
            &pool,
            &v1,
            &space,
            &thread,
            &sealed_x,
            0,
            "x marks the spot",
            &owner,
            30,
        )
        .await;
        seed_message(&pool, &thread, &plain_x, 1, "y x y plain", &owner, 20).await;
        let hits = search(&client, &base, &cookie, &space, "x").await;
        let ids: Vec<&str> = hits
            .iter()
            .map(|h| h["messageId"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [plain_x.as_str(), sealed_x.as_str()],
            "one-letter query"
        );

        let sealed_cjk = format!("msg-cjk-{run}");
        let plain_cjk = format!("msg-pcjk-{run}");
        seed_sealed_message(
            &pool,
            &v1,
            &space,
            &thread,
            &sealed_cjk,
            2,
            "alpha 中文测试 omega",
            &owner,
            10,
        )
        .await;
        seed_message(&pool, &thread, &plain_cjk, 3, "plain 文测 here", &owner, 5).await;
        // 文测 is mid-run: only the pair predicate reaches the sealed row.
        let hits = search(&client, &base, &cookie, &space, "文测").await;
        let ids: Vec<&str> = hits
            .iter()
            .map(|h| h["messageId"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [plain_cjk.as_str(), sealed_cjk.as_str()],
            "han pair query"
        );
    })
    .await;
}

/// Test 4 (Q2, Q11): `%`, `_`, `\` and a quotation mark in the query
/// find only themselves.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_wildcards_are_literal() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("search-wild-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let bot = format!("bot-wild-{run}");
        seed_bot(&pool, &space, &owner, &bot, "Scout", "", "shared", false).await;
        let thread = format!("thread-wild-{run}");
        seed_thread(&pool, &space, &thread, Some(&bot), None, None, None, &owner).await;

        let cases: [(&str, &[(&str, &str)]); 4] = [
            (
                "%",
                &[
                    ("pct-yes", "discount 50% today"),
                    ("pct-no", "discount 50X today"),
                ],
            ),
            (
                "_",
                &[
                    ("und-yes", "under_score here"),
                    ("und-no", "underXscore here"),
                ],
            ),
            (
                "\\",
                &[("bs-yes", "back\\slash here"), ("bs-no", "backslash here")],
            ),
            (
                "\"",
                &[("q-yes", "say \"hi\" there"), ("q-no", "say hi there")],
            ),
        ];
        for (index, (query, messages)) in cases.iter().enumerate() {
            for (slot, (label, text)) in messages.iter().enumerate() {
                let id = format!("msg-{label}-{run}");
                seed_message(
                    &pool,
                    &thread,
                    &id,
                    (index * 2 + slot) as i32,
                    text,
                    &owner,
                    30 - (index as i64 * 2 + slot as i64),
                )
                .await;
            }
            let hits = search(&client, &base, &cookie, &space, query).await;
            let yes = format!("msg-{}-{run}", messages[0].0);
            let ids: Vec<&str> = hits
                .iter()
                .map(|h| h["messageId"].as_str().unwrap())
                .collect();
            assert_eq!(ids, [yes.as_str()], "query {query:?} finds only itself");
        }
    })
    .await;
}

/// Test 5 (Q12, Q13): 120 messages share the words but not the
/// phrase; the older phrase message is still found past page one.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_phrase_past_first_page() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("search-pages-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let bot = format!("bot-pages-{run}");
        seed_bot(&pool, &space, &owner, &bot, "Scout", "", "shared", false).await;
        let thread = format!("thread-pages-{run}");
        seed_thread(&pool, &space, &thread, Some(&bot), None, None, None, &owner).await;

        let ring = test_ring();
        let v1 = ensure_v1(&pool, &ring, &space).await;
        let phrase = format!("msg-phrase-{run}");
        seed_sealed_message(
            &pool,
            &v1,
            &space,
            &thread,
            &phrase,
            0,
            "the quartz update daily",
            &owner,
            1000,
        )
        .await;
        for i in 0..120 {
            let id = format!("msg-fill-{run}-{i:03}");
            seed_sealed_message(
                &pool,
                &v1,
                &space,
                &thread,
                &id,
                (i + 1) as i32,
                &format!("quartz item{i} update"),
                &owner,
                500 - i,
            )
            .await;
        }
        let hits = search(&client, &base, &cookie, &space, "quartz update").await;
        assert_eq!(hits.len(), 1, "only the phrase message: {hits:?}");
        assert_eq!(hits[0]["messageId"], phrase);
        assert_eq!(hits[0]["snippet"], "the quartz update daily");
    })
    .await;
}

/// Test 6 (Q7, Q9, Q10): a private bot's two members each find only
/// their own messages, files and routines; the shared thread of a
/// private bot gives nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_private_bot_isolation() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie_a) =
            signup(&client, &base, &format!("search-priv-a-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        let (other, cookie_b) =
            signup(&client, &base, &format!("search-priv-b-{run}@example.com")).await;
        add_member(&pool, &org, &other, &format!("sm-priv-{run}")).await;

        let bot = format!("bot-priv-{run}");
        seed_bot(
            &pool,
            &space,
            &owner,
            &bot,
            "PrivateBot",
            "",
            "private",
            false,
        )
        .await;
        let shared_thread = format!("thread-shared-{run}");
        let thread_a = format!("thread-a-{run}");
        let thread_b = format!("thread-b-{run}");
        seed_thread(
            &pool,
            &space,
            &shared_thread,
            Some(&bot),
            None,
            None,
            None,
            &owner,
        )
        .await;
        seed_thread(
            &pool,
            &space,
            &thread_a,
            None,
            Some(&bot),
            Some(&owner),
            None,
            &owner,
        )
        .await;
        seed_thread(
            &pool,
            &space,
            &thread_b,
            None,
            Some(&bot),
            Some(&other),
            None,
            &other,
        )
        .await;

        let msg_shared = format!("msg-sh-{run}");
        let msg_a = format!("msg-pa-{run}");
        let msg_b = format!("msg-pb-{run}");
        seed_message(
            &pool,
            &shared_thread,
            &msg_shared,
            0,
            "shared quartz secret",
            &owner,
            30,
        )
        .await;
        seed_message(
            &pool,
            &thread_a,
            &msg_a,
            0,
            "alpha quartz secret",
            &owner,
            20,
        )
        .await;
        seed_message(
            &pool,
            &thread_b,
            &msg_b,
            0,
            "beta quartz secret",
            &other,
            10,
        )
        .await;

        let file_a = format!("art-a-{run}");
        let file_b = format!("art-b-{run}");
        seed_artifact(
            &pool,
            &space,
            &owner,
            &file_a,
            Some(&bot),
            None,
            Some(&owner),
            "quartz-a.txt",
            "text/plain",
            1,
        )
        .await;
        seed_artifact(
            &pool,
            &space,
            &owner,
            &file_b,
            Some(&bot),
            None,
            Some(&other),
            "quartz-b.txt",
            "text/plain",
            1,
        )
        .await;
        let name_a = format!("msg-na-{run}");
        let name_b = format!("msg-nb-{run}");
        seed_message(
            &pool,
            &thread_a,
            &name_a,
            1,
            &format!("file {file_a} attached"),
            &owner,
            15,
        )
        .await;
        seed_message(
            &pool,
            &thread_b,
            &name_b,
            1,
            &format!("file {file_b} attached"),
            &other,
            5,
        )
        .await;

        let routine_a = format!("rt-a-{run}");
        let routine_b = format!("rt-b-{run}");
        seed_routine(
            &pool,
            &space,
            &owner,
            &routine_a,
            &bot,
            Some(&owner),
            &thread_a,
            "Alpha routine",
            "quartz alpha routine",
        )
        .await;
        seed_routine(
            &pool,
            &space,
            &other,
            &routine_b,
            &bot,
            Some(&other),
            &thread_b,
            "Beta routine",
            "quartz beta routine",
        )
        .await;

        let hits = search(&client, &base, &cookie_a, &space, "quartz").await;
        let kinds: Vec<&str> = hits.iter().map(|h| h["kind"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            ["file", "routine", "message"],
            "owner sees only own: {hits:?}"
        );
        assert_eq!(hits[0]["artifactId"], file_a);
        assert_eq!(hits[1]["routineId"], routine_a);
        assert_eq!(hits[2]["messageId"], msg_a);

        // The other member sees their own side only.
        let hits_b = search(&client, &base, &cookie_b, &space, "quartz").await;
        let kinds_b: Vec<&str> = hits_b.iter().map(|h| h["kind"].as_str().unwrap()).collect();
        assert_eq!(
            kinds_b,
            ["file", "routine", "message"],
            "other member: {hits_b:?}"
        );
        assert_eq!(hits_b[0]["artifactId"], file_b);
        assert_eq!(hits_b[1]["routineId"], routine_b);
        assert_eq!(hits_b[2]["messageId"], msg_b);
    })
    .await;
}

/// Test 7 (Q4, Q7): archived bot, archived group, and a group with
/// too few active members give no hit of any kind.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_archived_gives_nothing() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("search-arch-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;

        let bot_arch = format!("bot-arch-{run}");
        seed_bot(
            &pool,
            &space,
            &owner,
            &bot_arch,
            "Quartz Old",
            "",
            "shared",
            true,
        )
        .await;
        let thread_arch = format!("thread-arch-{run}");
        seed_thread(
            &pool,
            &space,
            &thread_arch,
            Some(&bot_arch),
            None,
            None,
            None,
            &owner,
        )
        .await;
        seed_message(
            &pool,
            &thread_arch,
            &format!("msg-arch-{run}"),
            0,
            "quartz old message",
            &owner,
            30,
        )
        .await;

        let bot_live = format!("bot-live-{run}");
        let bot_dead = format!("bot-dead-{run}");
        seed_bot(
            &pool, &space, &owner, &bot_live, "Live", "", "shared", false,
        )
        .await;
        seed_bot(&pool, &space, &owner, &bot_dead, "Dead", "", "shared", true).await;

        let group_arch = format!("group-arch-{run}");
        seed_group(
            &pool,
            &space,
            &owner,
            &group_arch,
            "Quartz Archive",
            true,
            &[&bot_live, &bot_dead],
            &format!("{run}a"),
        )
        .await;
        let group_thin = format!("group-thin-{run}");
        seed_group(
            &pool,
            &space,
            &owner,
            &group_thin,
            "Quartz Thin",
            false,
            &[&bot_live, &bot_dead],
            &format!("{run}b"),
        )
        .await;
        let thread_thin = format!("thread-thin-{run}");
        seed_thread(
            &pool,
            &space,
            &thread_thin,
            None,
            None,
            None,
            Some(&group_thin),
            &owner,
        )
        .await;
        seed_message(
            &pool,
            &thread_thin,
            &format!("msg-thin-{run}"),
            0,
            "quartz thin message",
            &owner,
            20,
        )
        .await;

        let file_thin = format!("art-thin-{run}");
        seed_artifact(
            &pool,
            &space,
            &owner,
            &file_thin,
            None,
            Some(&group_thin),
            None,
            "quartz-thin.txt",
            "text/plain",
            3,
        )
        .await;
        seed_message(
            &pool,
            &thread_thin,
            &format!("msg-thin-name-{run}"),
            1,
            &format!("see {file_thin}"),
            &owner,
            10,
        )
        .await;

        let hits = search(&client, &base, &cookie, &space, "quartz").await;
        assert_eq!(hits, Vec::<Value>::new(), "archived and thin give nothing");
    })
    .await;
}

/// Test 8 (Q7): a file no message names, and a screenshot-only
/// type, give no hit.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_unnamed_and_hidden_files() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("search-file-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let bot = format!("bot-file-{run}");
        seed_bot(&pool, &space, &owner, &bot, "Scout", "", "shared", false).await;
        let thread = format!("thread-file-{run}");
        seed_thread(&pool, &space, &thread, Some(&bot), None, None, None, &owner).await;

        seed_artifact(
            &pool,
            &space,
            &owner,
            &format!("art-orphan-{run}"),
            Some(&bot),
            None,
            None,
            "quartz-orphan.txt",
            "text/plain",
            9,
        )
        .await;
        let shot = format!("art-shot-{run}");
        seed_artifact(
            &pool,
            &space,
            &owner,
            &shot,
            Some(&bot),
            None,
            None,
            "quartz-shot.png",
            "image/png;profile=step-screenshot",
            9,
        )
        .await;
        seed_message(
            &pool,
            &thread,
            &format!("msg-shot-{run}"),
            0,
            &format!("shot {shot} done"),
            &owner,
            10,
        )
        .await;

        let hits = search(&client, &base, &cookie, &space, "quartz").await;
        assert_eq!(
            hits,
            Vec::<Value>::new(),
            "orphan and screenshot files give nothing"
        );
    })
    .await;
}

/// Test 9 (Q5, Q17): 30 matching messages and 5 bots — 25 hits,
/// the 5 conversations first.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_budget_caps_at_25() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("search-cap-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;

        let mut bot_ids = Vec::new();
        for i in 0..5 {
            let bot = format!("bot-cap-{run}-{i}");
            seed_bot(
                &pool,
                &space,
                &owner,
                &bot,
                &format!("Quartz Bot {i}"),
                "",
                "shared",
                false,
            )
            .await;
            bot_ids.push(bot);
        }
        let thread = format!("thread-cap-{run}");
        seed_thread(
            &pool,
            &space,
            &thread,
            Some(bot_ids[0].as_str()),
            None,
            None,
            None,
            &owner,
        )
        .await;
        for seq in 0..30 {
            seed_message(
                &pool,
                &thread,
                &format!("msg-cap-{run}-{seq:02}"),
                seq,
                &format!("quartz message {seq}"),
                &owner,
                i64::from(100 - seq),
            )
            .await;
        }

        let hits = search(&client, &base, &cookie, &space, "quartz").await;
        assert_eq!(hits.len(), 25);
        for (index, bot) in bot_ids.iter().enumerate() {
            assert_eq!(hits[index]["kind"], "conversation");
            assert_eq!(hits[index]["botId"].as_str(), Some(bot.as_str()));
        }
        let seqs: Vec<i64> = hits[5..]
            .iter()
            .map(|h| h["seq"].as_i64().unwrap())
            .collect();
        assert_eq!(
            seqs,
            (10..30).rev().collect::<Vec<i64>>(),
            "20 newest messages"
        );
    })
    .await;
}

/// Test 10 (Q15, Q16): two links in one message, one of them twice;
/// links in bold and in brackets.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_links_dedupe_and_unwrap() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("search-links-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let bot = format!("bot-links-{run}");
        seed_bot(&pool, &space, &owner, &bot, "Scout", "", "shared", false).await;
        let thread = format!("thread-links-{run}");
        seed_thread(&pool, &space, &thread, Some(&bot), None, None, None, &owner).await;

        seed_message(
            &pool,
            &thread,
            &format!("msg-links1-{run}"),
            0,
            "see https://a.example/quartz and https://b.example/quartz and https://a.example/quartz again",
            &owner,
            20,
        )
        .await;
        seed_message(
            &pool,
            &thread,
            &format!("msg-links2-{run}"),
            1,
            "**https://c.example/quartz** and [https://d.example/quartz]",
            &owner,
            10,
        )
        .await;

        let hits = search(&client, &base, &cookie, &space, "quartz").await;
        let mut urls: Vec<&str> = hits
            .iter()
            .filter(|h| h["kind"] == "link")
            .map(|h| h["url"].as_str().unwrap())
            .collect();
        urls.sort_unstable();
        assert_eq!(
            urls,
            [
                "https://a.example/quartz",
                "https://b.example/quartz",
                "https://c.example/quartz",
                "https://d.example/quartz",
            ]
        );
        assert_eq!(
            hits.iter().filter(|h| h["kind"] == "message").count(),
            2,
            "one message hit per message"
        );
    })
    .await;
}

/// Test 11 (Q14): the dotted İ expansion and an emoji at the cut.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_snippet_boundaries() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("search-snip-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let bot = format!("bot-snip-{run}");
        seed_bot(&pool, &space, &owner, &bot, "Scout", "", "shared", false).await;
        let thread = format!("thread-snip-{run}");
        seed_thread(&pool, &space, &thread, Some(&bot), None, None, None, &owner).await;

        let dotted = "\u{130}";
        let face = "\u{1F600}";
        let text_a = format!("{} needle result details", dotted.repeat(50));
        let body_b = format!("{face}{}needle{}😀z", "a".repeat(39), "b".repeat(72));
        let text_b = format!("xxxxx{body_b}");
        let msg_a = format!("msg-snip-a-{run}");
        let msg_b = format!("msg-snip-b-{run}");
        seed_message(&pool, &thread, &msg_a, 0, &text_a, &owner, 20).await;
        seed_message(&pool, &thread, &msg_b, 1, &text_b, &owner, 10).await;

        let hits = search(&client, &base, &cookie, &space, "needle").await;
        assert_eq!(hits.len(), 2, "{hits:?}");
        let by_id: std::collections::HashMap<&str, &str> = hits
            .iter()
            .map(|h| {
                (
                    h["messageId"].as_str().unwrap(),
                    h["snippet"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            by_id[msg_a.as_str()],
            format!("…{} needle result details", dotted.repeat(39))
        );
        let body_inner = format!("{face}{}needle{}", "a".repeat(39), "b".repeat(72));
        assert_eq!(by_id[msg_b.as_str()], format!("…{body_inner}…"));
    })
    .await;
}

/// Test 12 (Q1): 201 characters refused; blanks give an empty
/// list; signed out 401; another space's content gives nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_search_validation_and_access() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("search-val-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let bot = format!("bot-val-{run}");
        seed_bot(&pool, &space, &owner, &bot, "Scout", "", "shared", false).await;
        let thread = format!("thread-val-{run}");
        seed_thread(&pool, &space, &thread, Some(&bot), None, None, None, &owner).await;
        seed_message(
            &pool,
            &thread,
            &format!("msg-val-{run}"),
            0,
            "uniqueTermXYZ lives here",
            &owner,
            10,
        )
        .await;

        let res = rpc(
            &client,
            &base,
            &cookie,
            &space,
            "search/query",
            json!({ "q": "a".repeat(201) }),
        )
        .await;
        assert_eq!(res.status(), 400, "201 characters refused");

        let hits = search(&client, &base, &cookie, &space, "   ").await;
        assert!(hits.is_empty(), "blank query");

        let anon = client
            .post(format!("{base}/rpc/search/query"))
            .header("x-rakazo-space-id", &space)
            .json(&json!({ "json": { "q": "uniqueTermXYZ" } }))
            .send()
            .await
            .unwrap();
        assert_eq!(anon.status(), 401, "signed out");

        let (other, ocookie) =
            signup(&client, &base, &format!("search-val-o-{run}@example.com")).await;
        let ospace = space_of(&pool, &other).await;
        let hits = search(&client, &base, &ocookie, &ospace, "uniqueTermXYZ").await;
        assert!(hits.is_empty(), "another space's content gives nothing");
    })
    .await;
}
