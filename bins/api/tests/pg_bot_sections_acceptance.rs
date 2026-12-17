//! ACC-10 gated PG acceptance over HTTP: bot list sections
//! (S1-S8) and the picture bot (A1-A2).

use serde_json::{Value, json};
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-bot-sections-secret!!!!";
const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
    ("ENCRYPTION_KEY", "test-encryption-key-for-sections-tests"),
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
        .json(&json!({ "email": email, "password": "correct horse battery", "name": "Sections User" }))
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

async fn add_member(pool: &PgPool, space: &str, org: &str, user: &str, id: &str) {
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
    // The member trigger already joins the default space; the
    // conflict clause covers both paths.
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, 'member', now())
           ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
    )
    .bind(id)
    .bind(space)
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

async fn rpc_status(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: &str,
    procedure: &str,
    input: Value,
) -> (u16, Value) {
    let res = rpc(client, base, cookie, space, procedure, input).await;
    let status = res.status().as_u16();
    let text = res.text().await.unwrap();
    let body = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
    (status, body)
}

async fn seed_bot(pool: &PgPool, space: &str, user: &str, id: &str, archived: bool) {
    if archived {
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt", "archivedAt")
               VALUES ($1, $2, $3, $1, 'blue', now(), now())"#,
        )
        .bind(id)
        .bind(space)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    } else {
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
               VALUES ($1, $2, $3, $1, 'blue', now())"#,
        )
        .bind(id)
        .bind(space)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn seed_group(pool: &PgPool, space: &str, user: &str, id: &str) {
    sqlx::query(
        r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "updatedAt")
           VALUES ($1, $2, $3, $1, now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

/// Test 1 (S1, S5, S8): create with targets, list after a restart,
/// rename, remove releases everything including the archived bot.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_sections_lifecycle() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("sec-life-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let bot1 = format!("bot-one-{run}");
        let bot_arch = format!("bot-arch-{run}");
        let group1 = format!("group-one-{run}");
        seed_bot(&pool, &space, &owner, &bot1, false).await;
        seed_bot(&pool, &space, &owner, &bot_arch, true).await;
        seed_group(&pool, &space, &owner, &group1).await;

        let ops = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "Ops" }),
        )
        .await;
        assert_eq!(ops["position"], 0);
        assert_eq!(ops["name"], "Ops");
        let ops_id = ops["id"].as_str().unwrap().to_owned();

        let alpha = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "Alpha", "botId": bot1 }),
        )
        .await;
        assert_eq!(alpha["position"], 1);
        let alpha_id = alpha["id"].as_str().unwrap().to_owned();

        // Filing the group into the same name reuses the section (S4/S6).
        let again = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "Alpha", "groupId": group1 }),
        )
        .await;
        assert_eq!(again["id"], alpha_id);

        // The archived bot sits in the section by direct write (the API
        // refuses archived targets; S8 counts it on release).
        sqlx::query(r#"UPDATE bots SET "sectionId" = $1 WHERE id = $2"#)
            .bind(&alpha_id)
            .bind(&bot_arch)
            .execute(&pool)
            .await
            .unwrap();

        // A fresh router (restart) reads the same sections, ordered.
        let base2 = serve(&url, &pool).await;
        let listed = rpc_ok(
            &client,
            &base2,
            &cookie,
            &space,
            "botSections/list",
            json!({}),
        )
        .await;
        let names: Vec<&str> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["Ops", "Alpha"]);
        assert!(listed[0].get("spaceId").is_none(), "list carries no space");

        let renamed = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/update",
            json!({ "sectionId": alpha_id, "name": "Beta" }),
        )
        .await;
        assert_eq!(renamed["name"], "Beta");
        assert_eq!(renamed["position"], 1);

        let removed = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/remove",
            json!({ "sectionId": alpha_id }),
        )
        .await;
        assert_eq!(removed["id"], alpha_id);
        assert_eq!(removed["releasedBots"], 2);
        assert_eq!(removed["releasedGroups"], 1);

        for id in [&bot1, &bot_arch] {
            let section: Option<String> =
                sqlx::query_scalar(r#"SELECT "sectionId" FROM bots WHERE id = $1"#)
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(section, None, "bot {id} released");
        }
        let group_section: Option<String> =
            sqlx::query_scalar(r#"SELECT "sectionId" FROM chat_groups WHERE id = $1"#)
                .bind(&group1)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(group_section, None, "group released");
        let listed = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/list",
            json!({}),
        )
        .await;
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["id"], ops_id);
    })
    .await;
}

/// Test 2 (S4, S6): a second member's same-name create conflicts
/// without a target, and files into the first member's section with
/// one.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_sections_second_member_name() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("sec-two-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        let (member, mcookie) =
            signup(&client, &base, &format!("sec-two-m-{run}@example.com")).await;
        add_member(&pool, &space, &org, &member, &format!("sm-{run}")).await;
        let bot1 = format!("bot-two-{run}");
        seed_bot(&pool, &space, &owner, &bot1, false).await;

        let first = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "Shared" }),
        )
        .await;
        let first_id = first["id"].as_str().unwrap().to_owned();

        // The member cannot take the name standalone (S4).
        let (status, body) = rpc_status(
            &client,
            &base,
            &mcookie,
            &space,
            "botSections/create",
            json!({ "name": "Shared" }),
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(body["json"]["code"], "CONFLICT");
        assert_eq!(body["json"]["message"], "Section name already used");

        // With a bot target, the member files into the owner's section.
        let filed = rpc_ok(
            &client,
            &base,
            &mcookie,
            &space,
            "botSections/create",
            json!({ "name": "Shared", "botId": bot1 }),
        )
        .await;
        assert_eq!(filed["id"], first_id);
        let bot_section: Option<String> =
            sqlx::query_scalar(r#"SELECT "sectionId" FROM bots WHERE id = $1"#)
                .bind(&bot1)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(bot_section.as_deref(), Some(first_id.as_str()));

        // The member reads and renames the owner's section too.
        let listed = rpc_ok(
            &client,
            &base,
            &mcookie,
            &space,
            "botSections/list",
            json!({}),
        )
        .await;
        assert_eq!(listed.as_array().unwrap().len(), 1);
        let renamed = rpc_ok(
            &client,
            &base,
            &mcookie,
            &space,
            "botSections/update",
            json!({ "sectionId": first_id, "name": "Renamed" }),
        )
        .await;
        assert_eq!(renamed["name"], "Renamed");
    })
    .await;
}

/// Test 3 (S4): two members create one name at the same moment
/// without a target: one 200, one 409, one row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_sections_concurrent_create() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("sec-conc-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        let (member, mcookie) =
            signup(&client, &base, &format!("sec-conc-m-{run}@example.com")).await;
        add_member(&pool, &space, &org, &member, &format!("smc-{run}")).await;

        let (one, two) = tokio::join!(
            rpc(
                &client,
                &base,
                &cookie,
                &space,
                "botSections/create",
                json!({ "name": "Race" })
            ),
            rpc(
                &client,
                &base,
                &mcookie,
                &space,
                "botSections/create",
                json!({ "name": "Race" })
            ),
        );
        let mut statuses = [one.status().as_u16(), two.status().as_u16()];
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 409]);
        let count: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM bot_sections WHERE "spaceId" = $1 AND name = 'Race'"#,
        )
        .bind(&space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
    })
    .await;
}

/// Test 4 (S2-S4): case counts, the length limit, both ids refused,
/// an archived target is 404.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_sections_validation() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("sec-val-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let bot1 = format!("bot-val-{run}");
        let group1 = format!("group-val-{run}");
        let bot_arch = format!("bot-val-arch-{run}");
        seed_bot(&pool, &space, &owner, &bot1, false).await;
        seed_bot(&pool, &space, &owner, &bot_arch, true).await;
        seed_group(&pool, &space, &owner, &group1).await;

        rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "Work" }),
        )
        .await;
        rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "work" }),
        )
        .await;
        let listed = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/list",
            json!({}),
        )
        .await;
        assert_eq!(
            listed.as_array().unwrap().len(),
            2,
            "Work and work are two sections"
        );

        let (status, _) = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "x".repeat(61) }),
        )
        .await;
        assert_eq!(status, 400, "61 chars refused");

        let (status, body) = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "Both", "botId": bot1, "groupId": group1 }),
        )
        .await;
        assert_eq!(status, 400, "both ids refused");
        assert_eq!(
            body["json"]["message"],
            "Provide at most one of botId or groupId"
        );

        let (status, _) = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "Arch", "botId": bot_arch }),
        )
        .await;
        assert_eq!(status, 404, "archived bot refused");

        let (status, _) = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "  " }),
        )
        .await;
        assert_eq!(status, 400, "blank name refused");

        // Trimming: the stored name has no surrounding space.
        let trimmed = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "  Padded  " }),
        )
        .await;
        assert_eq!(trimmed["name"], "Padded");
    })
    .await;
}

/// Test 5 (S7, S8): a section id of another space is 404 in update
/// and remove, and nothing changes there.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_sections_foreign_space() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("sec-foreign-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let (other, ocookie) =
            signup(&client, &base, &format!("sec-foreign-o-{run}@example.com")).await;
        let ospace = space_of(&pool, &other).await;

        let foreign = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "Mine" }),
        )
        .await;
        let foreign_id = foreign["id"].as_str().unwrap().to_owned();

        let (status, _) = rpc_status(
            &client,
            &base,
            &ocookie,
            &ospace,
            "botSections/update",
            json!({ "sectionId": foreign_id, "name": "Stolen" }),
        )
        .await;
        assert_eq!(status, 404, "foreign update");
        let (status, _) = rpc_status(
            &client,
            &base,
            &ocookie,
            &ospace,
            "botSections/remove",
            json!({ "sectionId": foreign_id }),
        )
        .await;
        assert_eq!(status, 404, "foreign remove");

        let listed = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/list",
            json!({}),
        )
        .await;
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["name"], "Mine");
    })
    .await;
}

/// Test 6 (S7): renaming to the same name leaves `updatedAt`
/// unchanged; a real rename bumps it and takes the conflict check.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_sections_same_name_rename() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("sec-same-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;

        let created = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "Steady" }),
        )
        .await;
        let id = created["id"].as_str().unwrap().to_owned();
        let before = created["updatedAt"].as_str().unwrap().to_owned();

        let same = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/update",
            json!({ "sectionId": id, "name": "Steady" }),
        )
        .await;
        assert_eq!(
            same["updatedAt"], before,
            "same-name rename keeps updatedAt"
        );

        rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "Other" }),
        )
        .await;
        let (status, body) = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/update",
            json!({ "sectionId": id, "name": "Other" }),
        )
        .await;
        assert_eq!(status, 409, "rename onto a taken name");
        assert_eq!(body["json"]["message"], "Section name already used");
    })
    .await;
}

/// Test 7: a space being deleted refuses create and rename; a
/// paused space refuses create; a same-name rename still answers.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_sections_space_states() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();

        // Deleting.
        let (owner, cookie) = signup(&client, &base, &format!("sec-del-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let created = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "Keep" }),
        )
        .await;
        let id = created["id"].as_str().unwrap().to_owned();
        let before = created["updatedAt"].as_str().unwrap().to_owned();
        sqlx::query(r#"UPDATE spaces SET "deletingAt" = clock_timestamp() WHERE id = $1"#)
            .bind(&space)
            .execute(&pool)
            .await
            .unwrap();

        let (status, body) = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/create",
            json!({ "name": "New" }),
        )
        .await;
        assert_eq!(status, 409, "create while deleting");
        assert_eq!(
            body["json"]["message"],
            "Space deletion is already in progress"
        );
        let (status, _) = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/update",
            json!({ "sectionId": id, "name": "Moved" }),
        )
        .await;
        assert_eq!(status, 409, "rename while deleting");

        let same = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botSections/update",
            json!({ "sectionId": id, "name": "Keep" }),
        )
        .await;
        assert_eq!(
            same["updatedAt"], before,
            "same-name rename answers while deleting"
        );

        // Paused.
        let (powner, pcookie) =
            signup(&client, &base, &format!("sec-pause-{run}@example.com")).await;
        let pspace = space_of(&pool, &powner).await;
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = clock_timestamp() WHERE id = $1"#)
            .bind(&pspace)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = rpc_status(
            &client,
            &base,
            &pcookie,
            &pspace,
            "botSections/create",
            json!({ "name": "New" }),
        )
        .await;
        assert_eq!(status, 403, "create while paused");
        assert_eq!(body["json"]["code"], "SPACE_PAUSED");
    })
    .await;
}

/// Test 8 (A1, A2): the designer bot with its values and a chat, no
/// run; a member barred from creating bots is refused; generation
/// answers false until the models area lands.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_sections_designer() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("sec-des-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        let (member, mcookie) =
            signup(&client, &base, &format!("sec-des-m-{run}@example.com")).await;
        add_member(&pool, &space, &org, &member, &format!("smd-{run}")).await;
        sqlx::query(
            r#"INSERT INTO space_policies ("spaceId", "membersCreateBots", "updatedAt")
               VALUES ($1, false, now())"#,
        )
        .bind(&space)
        .execute(&pool)
        .await
        .unwrap();

        // A barred member is refused (A1).
        let (status, body) = rpc_status(
            &client,
            &base,
            &mcookie,
            &space,
            "botAvatars/createDesigner",
            json!({}),
        )
        .await;
        assert_eq!(status, 403, "barred member");
        assert_eq!(
            body["json"]["message"],
            "Only this Space's owner can create bots here"
        );

        // The owner creates the designer.
        let bot = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botAvatars/createDesigner",
            json!({}),
        )
        .await;
        assert_eq!(bot["name"], "Avatar designer");
        assert_eq!(bot["description"], "");
        assert_eq!(bot["instructions"], "");
        assert_eq!(bot["notifyOnFinish"], true);
        let bot_id = bot["id"].as_str().unwrap().to_owned();

        let row: (String, String, String, bool) = sqlx::query_as(
            r#"SELECT name, description, instructions, "notifyOnFinish" FROM bots WHERE id = $1"#,
        )
        .bind(&bot_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row,
            ("Avatar designer".into(), String::new(), String::new(), true)
        );

        let thread: String =
            sqlx::query_scalar(r#"SELECT id FROM threads WHERE "botId" = $1 LIMIT 1"#)
                .bind(&bot_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!thread.is_empty(), "the designer has a chat");

        let runs: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM runs WHERE "botId" = $1"#)
            .bind(&bot_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(runs, 0, "no greeting run");

        // No picture source until the models area lands (A2).
        let generation = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "botAvatars/generation",
            json!({}),
        )
        .await;
        assert_eq!(generation, json!({ "available": false }));
    })
    .await;
}
