//! Postgres twins proof for `spaces.*` + `bots.update/remove/reorder`
//! (gated): boots the served `live_router` with
//! `RAKAZO_STORE=postgres` over a real pool and drives the procedures
//! over HTTP — spaces create/list/get and bots update/reorder/remove
//! (including the group-dissolve cascade) — then asserts the rows
//! landed in Postgres tables, so a silent in-memory fallback or a
//! typed 501 cannot pass.
//!
//! Gated like `pg_cutover.rs`: skips cleanly (pass) when
//! `TEST_DATABASE_URL` is unset/empty. Run with e.g.
//! `TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55442/rakazo_qa`.
//! The exported base schema is applied through the project's own
//! migrate path (`rakazo_db::migrate::migrate_all`). This binary
//! holds exactly one test so the process-global `RAKAZO_STORE`
//! selection cannot race a sibling test.

use rakazo_api::app::{AppState, live_router, selected_pg_stores};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};

fn nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

async fn post_json(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    cookie: &str,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    let response = client
        .post(format!("{base}{path}"))
        .header("cookie", cookie)
        .json(&body)
        .send()
        .await
        .expect("request sends");
    let status = response.status().as_u16();
    let value = response.json().await.expect("response is JSON");
    (status, value)
}

async fn count_where(pool: &PgPool, sql: &'static str, bind: &str) -> i64 {
    sqlx::query(sql)
        .bind(bind)
        .fetch_one(pool)
        .await
        .expect("count query")
        .try_get::<i64, _>("c")
        .expect("count value")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_spaces_bots_http_flow_over_postgres() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // Single test in this binary: the env selection cannot leak into
    // sibling test binaries (separate processes).
    // SAFETY: single-threaded access within this test binary.
    unsafe { std::env::set_var("RAKAZO_STORE", "postgres") };

    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema via rakazo-db migrate path");

    let state = AppState::new(Some(url.clone()));
    assert!(
        selected_pg_stores(&state).is_some(),
        "RAKAZO_STORE=postgres + pool must resolve the PG store twins"
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, live_router(state)).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();
    let run = nonce();
    let email = format!("pgspaces-{run}@example.com");

    // Sign-up over HTTP (PG-backed AuthStore).
    let (status, signup_body) = post_json(
        &client,
        &base,
        "/api/auth/sign-up/email",
        "",
        serde_json::json!({
            "email": email, "password": "correct horse battery", "name": "Pg Spaces"
        }),
    )
    .await;
    assert_eq!(status, 200, "sign-up must succeed over PG");
    let token = signup_body["token"].as_str().unwrap().to_owned();
    let user_id = signup_body["user"]["id"].as_str().unwrap().to_owned();
    let cookie = format!("better-auth.session_token={token}");
    // The resolver's default actor space (no x-rakazo-space-id header).
    let default_space = format!("space_{user_id}");
    let org_id = format!("org-pgspaces-{run}");

    // Seed the bootstrap rows sign-up does not create (organization,
    // default space, owner memberships) — the rows auth bootstrap /
    // org seed owns in production.
    sqlx::query(
        r#"INSERT INTO "organization" ("id", "name", "slug", "createdAt")
           VALUES ($1, 'Pg Spaces Org', $2, now())"#,
    )
    .bind(&org_id)
    .bind(format!("pgspaces-{run}"))
    .execute(&pool)
    .await
    .expect("seed organization");
    sqlx::query(
        r#"INSERT INTO "spaces"
           ("id", "organizationId", "name", "isDefault", "createdByUserId", "createdAt")
           VALUES ($1, $2, 'Home', TRUE, $3, now())"#,
    )
    .bind(&default_space)
    .bind(&org_id)
    .bind(&user_id)
    .execute(&pool)
    .await
    .expect("seed default space");
    sqlx::query(
        r#"INSERT INTO "member" ("id", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $2, $3, 'owner', now())"#,
    )
    .bind(format!("member-{run}"))
    .bind(&org_id)
    .bind(&user_id)
    .execute(&pool)
    .await
    .expect("seed organization member");
    sqlx::query(
        r#"INSERT INTO "space_members"
           ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $2, $3, $4, 'owner', now())"#,
    )
    .bind(format!("space-member-{run}"))
    .bind(&default_space)
    .bind(&org_id)
    .bind(&user_id)
    .execute(&pool)
    .await
    .expect("seed space member");

    // bots.create Alpha + Beta over the PG backend.
    let create_bot = |name: &'static str, instructions: &'static str| {
        let client = client.clone();
        let base = base.clone();
        let cookie = cookie.clone();
        async move {
            post_json(
                &client,
                &base,
                "/rpc/bots/create",
                &cookie,
                serde_json::json!({"json": {"name": name, "instructions": instructions}}),
            )
            .await
        }
    };
    let (status, body) = create_bot("Alpha", "do alpha things").await;
    assert_eq!(status, 200, "bots.create Alpha: {body}");
    let alpha_id = body["json"]["id"].as_str().unwrap().to_owned();
    let (status, body) = create_bot("Beta", "").await;
    assert_eq!(status, 200, "bots.create Beta: {body}");
    let beta_id = body["json"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        count_where(
            &pool,
            r#"SELECT COUNT(*) AS c FROM "bots" WHERE "id" = $1"#,
            &alpha_id
        )
        .await,
        1,
        "alpha bot row in PG"
    );

    // bots.update: rename lands in PG; stale expectedInstructions 409s.
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/update",
        &cookie,
        serde_json::json!({"json": {"botId": alpha_id.clone(), "name": "Alpha2"}}),
    )
    .await;
    assert_eq!(status, 200, "bots.update rename: {body}");
    assert_eq!(body["json"]["name"], "Alpha2");
    let name_row = sqlx::query(r#"SELECT "name" AS name FROM "bots" WHERE "id" = $1"#)
        .bind(&alpha_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name_row.try_get::<String, _>("name").unwrap(), "Alpha2");

    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/update",
        &cookie,
        serde_json::json!({"json": {
            "botId": alpha_id.clone(), "expectedInstructions": "stale", "name": "Nope"
        }}),
    )
    .await;
    assert_eq!(status, 409, "stale expectedInstructions conflicts: {body}");
    assert_eq!(body["json"]["code"], "CONFLICT", "conflict body: {body}");

    // bots.update instructions change appends history (old text kept).
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/update",
        &cookie,
        serde_json::json!({"json": {"botId": alpha_id.clone(), "instructions": "do alpha things v2"}}),
    )
    .await;
    assert_eq!(status, 200, "bots.update instructions: {body}");
    assert_eq!(body["json"]["instructions"], "do alpha things v2");
    let history = &body["json"]["instructionHistory"];
    assert_eq!(
        history.as_array().map(Vec::len),
        Some(1),
        "history: {history}"
    );
    assert_eq!(history[0]["instructions"], "do alpha things");
    let history_row =
        sqlx::query(r#"SELECT "instructionHistory"::text AS h FROM "bots" WHERE "id" = $1"#)
            .bind(&alpha_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let stored_history: serde_json::Value =
        serde_json::from_str(&history_row.try_get::<String, _>("h").unwrap()).unwrap();
    assert_eq!(
        stored_history.as_array().map(Vec::len),
        Some(1),
        "PG instructionHistory: {stored_history}"
    );

    // bots.update on a missing bot is a typed 404, not a 501.
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/update",
        &cookie,
        serde_json::json!({"json": {"botId": "bot_missing_pg", "name": "Nope"}}),
    )
    .await;
    assert_eq!(status, 404, "update missing bot: {body}");
    assert_eq!(body["json"]["code"], "NOT_FOUND");

    // bots.reorder: [Alpha, Beta] -> [Beta, Alpha] with expected order.
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/reorder",
        &cookie,
        serde_json::json!({"json": {
            "botIds": [beta_id.clone(), alpha_id.clone()], "expectedBotIds": [alpha_id.clone(), beta_id.clone()]
        }}),
    )
    .await;
    assert_eq!(status, 200, "bots.reorder: {body}");
    assert_eq!(body["json"]["ok"], true);
    let pos_row = sqlx::query(r#"SELECT "position" AS position FROM "bots" WHERE "id" = $1"#)
        .bind(&beta_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        pos_row.try_get::<i32, _>("position").unwrap(),
        0,
        "beta moved first in PG"
    );
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/list",
        &cookie,
        serde_json::json!({"json": {}}),
    )
    .await;
    assert_eq!(status, 200, "bots.list after reorder: {body}");
    let listed_ids: Vec<String> = body["json"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(listed_ids, vec![beta_id.clone(), alpha_id.clone()]);

    // Stale expected order conflicts; a partial set is a 404.
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/reorder",
        &cookie,
        serde_json::json!({"json": {
            "botIds": [alpha_id.clone(), beta_id.clone()], "expectedBotIds": [alpha_id.clone(), beta_id.clone()]
        }}),
    )
    .await;
    assert_eq!(status, 409, "stale reorder conflicts: {body}");
    assert_eq!(body["json"]["code"], "CONFLICT", "conflict body: {body}");
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/reorder",
        &cookie,
        serde_json::json!({"json": {"botIds": [alpha_id.clone()]}}),
    )
    .await;
    assert_eq!(status, 404, "partial reorder set: {body}");
    assert_eq!(body["json"]["code"], "NOT_FOUND");

    // Pinned update sorts Alpha first again (PG row + list order).
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/update",
        &cookie,
        serde_json::json!({"json": {"botId": alpha_id.clone(), "pinned": true}}),
    )
    .await;
    assert_eq!(status, 200, "bots.update pinned: {body}");
    assert_eq!(body["json"]["pinned"], true);
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/list",
        &cookie,
        serde_json::json!({"json": {}}),
    )
    .await;
    assert_eq!(status, 200, "bots.list after pin: {body}");
    assert_eq!(body["json"][0]["id"], alpha_id);

    // spaces.create: new sibling space in the seeded organization.
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/spaces/create",
        &cookie,
        serde_json::json!({"json": {"name": "Lab"}}),
    )
    .await;
    assert_eq!(status, 200, "spaces.create: {body}");
    let lab_id = body["json"]["id"].as_str().unwrap().to_owned();
    assert_eq!(body["json"]["name"], "Lab");
    assert_eq!(body["json"]["isDefault"], false);
    assert_eq!(body["json"]["botCount"], 0);
    let space_row = sqlx::query(
        r#"SELECT "organizationId" AS organization_id, "createdByUserId" AS creator_id
           FROM "spaces" WHERE "id" = $1"#,
    )
    .bind(&lab_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        space_row.try_get::<String, _>("organization_id").unwrap(),
        org_id,
        "lab space lands in the seeded organization"
    );
    assert_eq!(
        space_row.try_get::<String, _>("creator_id").unwrap(),
        user_id
    );
    let member_row = sqlx::query(
        r#"SELECT "role" AS role FROM "space_members"
           WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(&lab_id)
    .bind(&user_id)
    .fetch_optional(&pool)
    .await
    .unwrap()
    .expect("creator membership row in PG");
    assert_eq!(member_row.try_get::<String, _>("role").unwrap(), "owner");

    // Blank name is a typed 400 (trimmed length rule).
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/spaces/create",
        &cookie,
        serde_json::json!({"json": {"name": "  "}}),
    )
    .await;
    assert_eq!(status, 400, "blank space name: {body}");
    assert_eq!(body["json"]["code"], "BAD_REQUEST");

    // spaces.list: current is the default space with both bots; the
    // Lab space rides along empty.
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/spaces/list",
        &cookie,
        serde_json::json!({"json": {}}),
    )
    .await;
    assert_eq!(status, 200, "spaces.list: {body}");
    assert_eq!(body["json"]["current"]["id"], default_space);
    assert_eq!(body["json"]["firstBotDue"], false);
    let current_names: Vec<String> = body["json"]["current"]["bots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        current_names.contains(&"Alpha2".to_owned()) && current_names.contains(&"Beta".to_owned()),
        "current bots: {current_names:?}"
    );
    let spaces = body["json"]["spaces"].as_array().unwrap();
    assert_eq!(spaces.len(), 2, "spaces: {spaces:?}");
    let lab_entry = spaces
        .iter()
        .find(|s| s["id"] == lab_id)
        .expect("lab space listed");
    assert_eq!(lab_entry["name"], "Lab");
    assert_eq!(lab_entry["botCount"], 0);
    assert_eq!(lab_entry["hasContent"], false);
    let home_entry = spaces
        .iter()
        .find(|s| s["id"] == default_space)
        .expect("default space listed");
    assert_eq!(home_entry["botCount"], 2);
    assert_eq!(home_entry["hasContent"], true);

    // spaces.get: member reads the lab space; a stranger id 404s.
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/spaces/get",
        &cookie,
        serde_json::json!({"json": {"spaceId": lab_id}}),
    )
    .await;
    assert_eq!(status, 200, "spaces.get lab: {body}");
    assert_eq!(body["json"]["name"], "Lab");
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/spaces/get",
        &cookie,
        serde_json::json!({"json": {"spaceId": "space_missing_pg"}}),
    )
    .await;
    assert_eq!(status, 404, "spaces.get missing: {body}");
    assert_eq!(body["json"]["code"], "NOT_FOUND");

    // Seed two groups over SQL (groups.* has no PG twin yet): group1
    // {Alpha, Beta} dissolves when Alpha goes; group2 {Alpha, Beta,
    // Gamma} survives with Beta + Gamma.
    let (status, body) = create_bot("Gamma", "").await;
    assert_eq!(status, 200, "bots.create Gamma: {body}");
    let gamma_id = body["json"]["id"].as_str().unwrap().to_owned();
    let group1_id = format!("group1-{run}");
    let group2_id = format!("group2-{run}");
    for (group_id, thread_id, members) in [
        (
            group1_id.clone(),
            format!("thread-g1-{run}"),
            vec![alpha_id.clone(), beta_id.clone()],
        ),
        (
            group2_id.clone(),
            format!("thread-g2-{run}"),
            vec![alpha_id.clone(), beta_id.clone(), gamma_id.clone()],
        ),
    ] {
        sqlx::query(
            r#"INSERT INTO "chat_groups"
               ("id", "spaceId", "userId", "name", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'Seeded group', now(), now())"#,
        )
        .bind(&group_id)
        .bind(&default_space)
        .bind(&user_id)
        .execute(&pool)
        .await
        .expect("seed group");
        sqlx::query(
            r#"INSERT INTO "threads" ("id", "spaceId", "groupId", "userId", "createdAt")
               VALUES ($1, $2, $3, $4, now())"#,
        )
        .bind(&thread_id)
        .bind(&default_space)
        .bind(&group_id)
        .bind(&user_id)
        .execute(&pool)
        .await
        .expect("seed group thread");
        for (index, bot_id) in members.iter().enumerate() {
            sqlx::query(
                r#"INSERT INTO "chat_group_members" ("id", "groupId", "botId", "createdAt")
                   VALUES ($1, $2, $3, now())"#,
            )
            .bind(format!("gm-{run}-{group_id}-{index}"))
            .bind(&group_id)
            .bind(bot_id)
            .execute(&pool)
            .await
            .expect("seed group member");
        }
    }

    // bots.remove Alpha: hard delete + tombstone + group1 dissolved.
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/remove",
        &cookie,
        serde_json::json!({"json": {"botId": alpha_id.clone()}}),
    )
    .await;
    assert_eq!(status, 200, "bots.remove Alpha: {body}");
    assert_eq!(body["json"]["ok"], true);
    let removed_groups: Vec<String> = body["json"]["removedGroupIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        removed_groups,
        vec![group1_id.clone()],
        "dissolved groups: {body}"
    );
    assert_eq!(
        count_where(
            &pool,
            r#"SELECT COUNT(*) AS c FROM "bots" WHERE "id" = $1"#,
            &alpha_id
        )
        .await,
        0,
        "alpha bot row hard-deleted in PG"
    );
    assert_eq!(
        count_where(
            &pool,
            r#"SELECT COUNT(*) AS c FROM "threads" WHERE "botId" = $1"#,
            &alpha_id
        )
        .await,
        0,
        "alpha thread row deleted in PG"
    );
    assert_eq!(
        count_where(
            &pool,
            r#"SELECT COUNT(*) AS c FROM "bot_deletions" WHERE "id" = $1"#,
            &alpha_id
        )
        .await,
        1,
        "bot_deletions tombstone in PG"
    );
    assert_eq!(
        count_where(
            &pool,
            r#"SELECT COUNT(*) AS c FROM "chat_groups" WHERE "id" = $1"#,
            &group1_id
        )
        .await,
        0,
        "group1 dissolved in PG"
    );
    assert_eq!(
        count_where(
            &pool,
            r#"SELECT COUNT(*) AS c FROM "chat_groups" WHERE "id" = $1"#,
            &group2_id
        )
        .await,
        1,
        "group2 survives in PG"
    );
    let survivor_count: i64 = sqlx::query(
        r#"SELECT COUNT(*) AS c FROM "chat_group_members"
           WHERE "groupId" = $1 AND "botId" IN ($2, $3)"#,
    )
    .bind(&group2_id)
    .bind(&beta_id)
    .bind(&gamma_id)
    .fetch_one(&pool)
    .await
    .unwrap()
    .try_get("c")
    .unwrap();
    assert_eq!(survivor_count, 2, "group2 keeps Beta + Gamma");

    // Removed bot reads 404 everywhere (get + second remove).
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/get",
        &cookie,
        serde_json::json!({"json": {"botId": alpha_id.clone()}}),
    )
    .await;
    assert_eq!(status, 404, "get removed bot: {body}");
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/remove",
        &cookie,
        serde_json::json!({"json": {"botId": alpha_id.clone()}}),
    )
    .await;
    assert_eq!(status, 404, "second remove: {body}");
    assert_eq!(body["json"]["code"], "NOT_FOUND");

    // Removing Beta now dissolves group2 (only Gamma would remain).
    let (status, body) = post_json(
        &client,
        &base,
        "/rpc/bots/remove",
        &cookie,
        serde_json::json!({"json": {"botId": beta_id.clone()}}),
    )
    .await;
    assert_eq!(status, 200, "bots.remove Beta: {body}");
    let removed_groups: Vec<String> = body["json"]["removedGroupIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        removed_groups,
        vec![group2_id.clone()],
        "group2 dissolved: {body}"
    );
    assert_eq!(
        count_where(
            &pool,
            r#"SELECT COUNT(*) AS c FROM "chat_groups" WHERE "id" = $1"#,
            &group2_id
        )
        .await,
        0,
        "group2 gone after Beta removal"
    );

    // Cleanup this run's rows (shared QA database stays reusable).
    cleanup(&pool, &default_space, &lab_id, &org_id, &user_id).await;
    // SAFETY: same single-test-binary access as the set above.
    unsafe { std::env::remove_var("RAKAZO_STORE") };
    pool.close().await;
}

async fn cleanup(pool: &PgPool, default_space: &str, lab_id: &str, org_id: &str, user_id: &str) {
    for sql in [
        r#"DELETE FROM "messages" WHERE "threadId" IN
           (SELECT "id" FROM "threads" WHERE "spaceId" IN ($1, $2))"#,
        r#"DELETE FROM "thread_reads" WHERE "spaceId" IN ($1, $2)"#,
        r#"DELETE FROM "chat_group_members" WHERE "groupId" IN
           (SELECT "id" FROM "chat_groups" WHERE "spaceId" IN ($1, $2))"#,
        r#"DELETE FROM "threads" WHERE "spaceId" IN ($1, $2)"#,
        r#"DELETE FROM "chat_groups" WHERE "spaceId" IN ($1, $2)"#,
        r#"DELETE FROM "bot_deletions" WHERE "spaceId" IN ($1, $2)"#,
        r#"DELETE FROM "bots" WHERE "spaceId" IN ($1, $2)"#,
        r#"DELETE FROM "bot_sections" WHERE "spaceId" IN ($1, $2)"#,
        r#"DELETE FROM "space_members" WHERE "spaceId" IN ($1, $2)"#,
        r#"DELETE FROM "spaces" WHERE "id" IN ($1, $2)"#,
    ] {
        let _ = sqlx::query(sql)
            .bind(default_space)
            .bind(lab_id)
            .execute(pool)
            .await;
    }
    let _ = sqlx::query(r#"DELETE FROM "member" WHERE "organizationId" = $1"#)
        .bind(org_id)
        .execute(pool)
        .await;
    let _ = sqlx::query(r#"DELETE FROM "organization" WHERE "id" = $1"#)
        .bind(org_id)
        .execute(pool)
        .await;
    let _ = sqlx::query(r#"DELETE FROM "session" WHERE "userId" = $1"#)
        .bind(user_id)
        .execute(pool)
        .await;
    let _ = sqlx::query(r#"DELETE FROM "account" WHERE "userId" = $1"#)
        .bind(user_id)
        .execute(pool)
        .await;
    let _ = sqlx::query(r#"DELETE FROM "user" WHERE "id" = $1"#)
        .bind(user_id)
        .execute(pool)
        .await;
}
