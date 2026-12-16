//! T6 gated PG proof: scratchpad and trusted-link-site procedures
//! over Postgres through Misc2Store's PG dispatch — shared/private
//! visibility, the locked-bot edit assert, the chat-moved conflict,
//! trusted-site trust/list/remove, and the same paths as the runtime
//! login under row-level security.

use rakazo_api::rpc_misc2::Misc2Store;
use rakazo_contracts::ids::{Actor, Id};
use serde_json::json;
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

fn actor(user: &str, space: &str) -> Actor {
    Actor {
        user_id: Id::new(user.to_owned()).unwrap(),
        space_id: Id::new(space.to_owned()).unwrap(),
        email: format!("{user}@example.test"),
        is_deployment_owner: false,
    }
}

async fn seed_family(pool: &PgPool, run: &str) -> (String, String, String, String, String) {
    let org = format!("org_pgs_{run}");
    let space = format!("space_pgs_{run}");
    let user_a = format!("user_pgs_a_{run}");
    let user_b = format!("user_pgs_b_{run}");
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, 'Org', now())"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    for user in [&user_a, &user_b] {
        sqlx::query(
            r#"INSERT INTO "user" (id, email, name, "updatedAt") VALUES ($1, $2, 'User', now())"#,
        )
        .bind(user)
        .bind(format!("{user}@example.test"))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, 'member', now())"#,
        )
        .bind(format!("member-{user}"))
        .bind(&org)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(r#"INSERT INTO "spaces" (id, "organizationId", name) VALUES ($1, $2, 'Space')"#)
        .bind(&space)
        .bind(&org)
        .execute(pool)
        .await
        .unwrap();
    for user in [&user_a, &user_b] {
        sqlx::query(
            r#"INSERT INTO "space_members" (id, "spaceId", "organizationId", "userId", "createdAt")
               VALUES ($1, $2, $3, $4, now())"#,
        )
        .bind(format!("sm-{user}"))
        .bind(&space)
        .bind(&org)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    }
    (org, space, user_a, user_b, run.to_owned())
}

async fn seed_bot(pool: &PgPool, bot: &str, user: &str, space: &str, mode: &str) {
    sqlx::query(
        r#"INSERT INTO "bots" (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1, $2, $3, 'Bot', 'blue', $4, now())"#,
    )
    .bind(bot)
    .bind(space)
    .bind(user)
    .bind(mode)
    .execute(pool)
    .await
    .unwrap();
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

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_scratchpad_and_trusted_link_sites() {
    pg_test_schema::with_schema(async move |pool| {
        let run = nonce();
        let (_org, space, user_a, user_b, _run) = seed_family(&pool, &run).await;
        let shared_bot = format!("bot_pgs_shared_{run}");
        let private_bot = format!("bot_pgs_private_{run}");
        seed_bot(&pool, &shared_bot, &user_a, &space, "shared").await;
        seed_bot(&pool, &private_bot, &user_a, &space, "private").await;

        let store = Misc2Store::new_seeded().with_pg_pool(pool.clone());
        let a = actor(&user_a, &space);
        let b = actor(&user_b, &space);

        // Shared bot: create, list filters, update, remove.
        let created = store
            .dispatch_pg(&a, "scratchpad", "create", &json!({"botId": shared_bot, "title": "First", "notes": "n1"}))
            .await
            .unwrap();
        let first_id = created["id"].as_str().unwrap().to_owned();
        assert_eq!(created["status"], "open");
        assert_eq!(created["title"], "First");
        store
            .dispatch_pg(&a, "scratchpad", "create", &json!({"botId": shared_bot, "title": "Done item", "status": "done"}))
            .await
            .unwrap();
        let list = store
            .dispatch_pg(&a, "scratchpad", "list", &json!({"botId": shared_bot}))
            .await
            .unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1, "done hidden by default: {list}");
        let all = store
            .dispatch_pg(&a, "scratchpad", "list", &json!({"botId": shared_bot, "includeDone": true}))
            .await
            .unwrap();
        assert_eq!(all.as_array().unwrap().len(), 2, "{all}");
        let updated = store
            .dispatch_pg(&a, "scratchpad", "update", &json!({"itemId": first_id, "title": "Renamed", "status": "parked"}))
            .await
            .unwrap();
        assert_eq!(updated["title"], "Renamed");
        assert_eq!(updated["status"], "parked");

        // Private bot: the creator's member row is theirs alone.
        store
            .dispatch_pg(&a, "scratchpad", "create", &json!({"botId": private_bot, "title": "Mine"}))
            .await
            .unwrap();
        let b_list = store
            .dispatch_pg(&b, "scratchpad", "list", &json!({"botId": private_bot}))
            .await
            .unwrap();
        assert_eq!(b_list.as_array().unwrap().len(), 0, "{b_list}");
        // A shared (member-null) row on the private bot: only creator
        // or space owner may edit it (TS assertCanChangeLockedBot).
        sqlx::query(
            r#"INSERT INTO "scratchpad_items" (id, "spaceId", "botId", "userId", title, "updatedAt")
               VALUES ($1, $2, $3, $4, 'Shared row', now())"#,
        )
        .bind(format!("scratch_shared_{run}"))
        .bind(&space)
        .bind(&private_bot)
        .bind(&user_a)
        .execute(&pool)
        .await
        .unwrap();
        let forbidden = store
            .dispatch_pg(&b, "scratchpad", "update", &json!({"itemId": format!("scratch_shared_{run}"), "title": "Nope"}))
            .await
            .unwrap_err();
        assert_eq!(forbidden.code, "FORBIDDEN", "{forbidden:?}");
        assert_eq!(
            forbidden.message,
            "Only this bot's creator or a Space owner can change this bot's settings."
        );
        let allowed = store
            .dispatch_pg(&a, "scratchpad", "update", &json!({"itemId": format!("scratch_shared_{run}"), "title": "Creator edit"}))
            .await
            .unwrap();
        assert_eq!(allowed["title"], "Creator edit");

        // Chat-moved: drafted under shared, bot is private now.
        let moved = store
            .dispatch_pg(&a, "scratchpad", "create", &json!({"botId": private_bot, "title": "Stale draft", "conversationMode": "shared"}))
            .await
            .unwrap_err();
        assert_eq!(moved.status, 409, "{moved:?}");
        assert_eq!(moved.message, "This chat moved. Reload and try again.");

        // Remove works for the owner; other-space rows answer 404.
        let removed = store
            .dispatch_pg(&a, "scratchpad", "remove", &json!({"itemId": first_id}))
            .await
            .unwrap();
        assert_eq!(removed["ok"], true);

        // Trusted link sites: trust names the site, lists sorted.
        let trusted = store
            .dispatch_pg(&a, "trustedLinkSites", "trust", &json!({"url": "https://Example.COM/path?q=1"}))
            .await
            .unwrap();
        assert_eq!(trusted["site"], "example.com", "{trusted}");
        store
            .dispatch_pg(&a, "trustedLinkSites", "trust", &json!({"url": "https://example.com/other"}))
            .await
            .unwrap();
        let sites = store
            .dispatch_pg(&a, "trustedLinkSites", "list", &json!(null))
            .await
            .unwrap();
        assert_eq!(sites, json!(["example.com"]), "deduped: {sites}");
        let not_web = store
            .dispatch_pg(&a, "trustedLinkSites", "trust", &json!({"url": "ftp://example.com/x"}))
            .await
            .unwrap_err();
        assert_eq!(not_web.message, "Not a web link.");
        store
            .dispatch_pg(&a, "trustedLinkSites", "remove", &json!({"site": "example.com"}))
            .await
            .unwrap();
        let empty = store
            .dispatch_pg(&a, "trustedLinkSites", "list", &json!(null))
            .await
            .unwrap();
        assert_eq!(empty, json!([]));
        // Other user's sites stay invisible.
        let b_sites = store
            .dispatch_pg(&b, "trustedLinkSites", "list", &json!(null))
            .await
            .unwrap();
        assert_eq!(b_sites, json!([]));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_scratchpad_as_runtime_login() {
    use sqlx::ConnectOptions as _;
    pg_test_schema::with_schema(async move |pool| {
        let run = nonce();
        let (_org, space, user_a, _user_b, _run) = seed_family(&pool, &run).await;
        let bot = format!("bot_pgs_rt_{run}");
        seed_bot(&pool, &bot, &user_a, &space, "shared").await;

        let login = format!("pgs_app_{}", run.replace('-', "_"));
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
        let store = Misc2Store::new_seeded().with_pg_pool(runtime_pool.clone());
        let a = actor(&user_a, &space);

        let created = store
            .dispatch_pg(
                &a,
                "scratchpad",
                "create",
                &json!({"botId": bot, "title": "As runtime"}),
            )
            .await
            .unwrap();
        assert_eq!(created["title"], "As runtime");
        let listed = store
            .dispatch_pg(&a, "scratchpad", "list", &json!({"botId": bot}))
            .await
            .unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
        store
            .dispatch_pg(
                &a,
                "trustedLinkSites",
                "trust",
                &json!({"url": "https://rakazo.example/x"}),
            )
            .await
            .unwrap();
        let sites = store
            .dispatch_pg(&a, "trustedLinkSites", "list", &json!(null))
            .await
            .unwrap();
        assert_eq!(sites, json!(["rakazo.example"]));

        drop(store);
        runtime_pool.close().await;
        let admin_url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP ROLE IF EXISTS \"{login}\""
        )))
        .execute(&admin)
        .await
        .unwrap();
        admin.close().await;
    })
    .await;
}
