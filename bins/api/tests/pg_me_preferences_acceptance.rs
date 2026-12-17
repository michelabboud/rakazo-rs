//! ACC-3 gated PG acceptance: `me` (M1-M9), `preferences/update`
//! with labs and the time-zone move (P1-P6, Z1-Z10), the bot
//! restyle pass (P5), `preferences/adoptTimezone` (A1) and the
//! env start refusals (M3, M4).

use serde_json::{Value, json};
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-me-test-secret-32chars-long!!";
const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
];
const ZONE_ENV: &[&str] = &[
    "TICKET_BOARD_ENABLED",
    "MAX_UPLOAD_SIZE_MB",
    "MAX_ATTACHMENTS_PER_MESSAGE",
    "RAKAZO_NAV_LINKS",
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

/// SAFETY: gated tests own the process env and run one at a time.
unsafe fn clear_env() {
    for key in [
        "RAKAZO_STORE",
        "NODE_ENV",
        "BETTER_AUTH_SECRET",
        "TICKET_BOARD_ENABLED",
        "MAX_UPLOAD_SIZE_MB",
        "MAX_ATTACHMENTS_PER_MESSAGE",
        "RAKAZO_NAV_LINKS",
        "RAKAZO_ADMIN_EMAILS",
        "MCP_STDIO_ENABLED",
        "MCP_STDIO_ALLOWED_COMMANDS",
        "COMPUTER_SETTINGS_ENABLED",
        "SANDBOX_PROVIDER",
        "RAKAZO_DESKTOP_STACK_TOKEN",
        "INGRESS_PUBLIC_URL",
        "RAKAZO_PUBLISHED_INBOUND_ORIGIN",
        "PI_DEFAULT_PROVIDER",
        "PI_DEFAULT_MODEL",
        "PI_DEFAULT_CREDENTIALS",
        "AGENT_RUNTIME",
        "ANTHROPIC_API_KEY",
        "OPENROUTER_API_KEY",
    ] {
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

/// Sign up over HTTP; returns (user id, cookie).
async fn signup(client: &reqwest::Client, base: &str, email: &str) -> (String, String) {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Pg Me"}))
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

async fn org_of(pool: &PgPool, space_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
        .bind(space_id)
        .fetch_one(pool)
        .await
        .expect("space org")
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
    assert_eq!(res.status(), 200, "{procedure} over PG");
    res.json::<Value>().await.unwrap()["json"].clone()
}

async fn me_of(client: &reqwest::Client, base: &str, cookie: &str, space: &str) -> Value {
    rpc_ok(client, base, cookie, Some(space), "me", json!({})).await
}

fn wall_instant(zone: &str, wall_ms: i64) -> i64 {
    rakazo_core::primitives::time::instant_of_wall_time(wall_ms, &|ms| {
        rakazo_db::zone_offset_ms(zone, ms)
    })
}

fn wall_of(zone: &str, instant_ms: i64) -> i64 {
    instant_ms + rakazo_db::zone_offset_ms(zone, instant_ms)
}

/// The next 09:00 wall clock in `zone` strictly after `now_ms` + 1 day.
fn next_nine_am(zone: &str, now_ms: i64) -> i64 {
    let offset = rakazo_db::zone_offset_ms(zone, now_ms);
    let today_wall = (now_ms + offset).div_euclid(86_400_000) * 86_400_000;
    wall_instant(zone, today_wall + 9 * 3_600_000 + 86_400_000)
}

/// Acceptance 1 (M1-M9): `me` for a new account, every field, and
/// again after a router restart on the same database.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_me_for_a_new_account() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    for key in ZONE_ENV {
        // SAFETY: this test owns its process environment.
        unsafe { std::env::remove_var(key) };
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let email = format!("acc3-me-{run}@example.com");
        let (user_id, cookie) = signup(&client, &base, &email).await;
        let space = space_of(&pool, &user_id).await;

        let me = me_of(&client, &base, &cookie, &space).await;
        assert_eq!(me["userId"], user_id);
        assert_eq!(me["spaceId"], space);
        assert_eq!(me["email"], email);
        assert_eq!(me["name"], "Pg Me");
        assert_eq!(me["isDeploymentOwner"], false);
        assert_eq!(me["isAdmin"], false);
        assert_eq!(me["avatarStyle"], "organic");
        assert_eq!(me["botAvatarSet"], "organic");
        assert_eq!(me["timezone"], Value::Null);
        assert_eq!(me["locale"], Value::Null);
        assert_eq!(
            me["chatPreferences"],
            json!({"composerModelPicker": null, "streamReplies": null, "notificationSounds": false})
        );
        assert_eq!(me["labs"], json!([]));
        assert_eq!(
            me["labsAvailable"],
            json!(["mail", "calendar", "board", "collections", "brief_updates"])
        );
        assert_eq!(me["ticketBoardEnabled"], false);
        assert_eq!(me["maxUploadSizeBytes"], 10 * 1024 * 1024);
        assert_eq!(me["maxAttachmentsPerMessage"], 10);
        assert_eq!(me["navLinks"], json!([]));
        assert_eq!(me["needsModel"], true);
        assert_eq!(me["defaultProvider"], "openrouter");
        assert_eq!(me["defaultModel"], Value::Null);
        assert_eq!(me["defaultCredentialId"], Value::Null);
        assert!(
            me.get("hostCredentialProvider").is_none_or(|v| v.is_null()),
            "no host provider: {me}"
        );
        assert!(me.get("hostCredentialSource").is_none_or(|v| v.is_null()));
        assert_eq!(me["computerHost"], Value::Null);
        assert_eq!(me["canChooseHostComputer"], false);
        assert_eq!(me["sandboxProvider"], "docker");
        assert_eq!(me["computerSettingsEnabled"], false);
        assert_eq!(me["templateSharingEnabled"], false);
        assert_eq!(me["mcpStdioEnabled"], false);
        assert_eq!(me["phoneCallsEnabled"], false);
        assert_eq!(me["billingEnabled"], false);
        assert_eq!(me["needsSignupSurvey"], false);
        assert_eq!(me["signupSurveyBeforePayment"], false);
        assert_eq!(me["onboardingWalkthrough"], false);
        assert_eq!(me["paymentWalletProvider"], Value::Null);
        assert!(me.get("meetingsEnabled").is_none(), "meetings absent: {me}");
        assert!(me.get("inboundOrigin").is_none(), "no inbound origin: {me}");

        // After a restart of the router on the same database: identical.
        let base2 = serve(&url, &pool).await;
        let again = me_of(&client, &base2, &cookie, &space).await;
        assert_eq!(again, me, "me survives a router restart");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 2 (M2, P3): `TICKET_BOARD_ENABLED=true` puts `board`
/// in labs (not labsAvailable), and toggling it on stores nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_me_deployment_board_lab() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    unsafe { std::env::set_var("TICKET_BOARD_ENABLED", "true") };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc3-board-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        let me = me_of(&client, &base, &cookie, &space).await;
        assert_eq!(me["ticketBoardEnabled"], true);
        assert!(
            me["labs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|lab| lab == "board"),
            "board in labs: {me}"
        );
        assert!(
            !me["labsAvailable"]
                .as_array()
                .unwrap()
                .iter()
                .any(|lab| lab == "board"),
            "board not available: {me}"
        );
        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "preferences/update",
            json!({"labToggle": {"feature": "board", "enabled": true}}),
        )
        .await;
        let stored: Vec<String> = sqlx::query_scalar(r#"SELECT labs FROM "user" WHERE id = $1"#)
            .bind(&user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            !stored.contains(&"board".to_owned()),
            "deployment lab not stored: {stored:?}"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 3 (P3): concurrent toggles of different features both
/// land; an unknown stored name survives (but never resolves).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_me_concurrent_lab_toggles() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc3-labs-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        sqlx::query(r#"UPDATE "user" SET labs = ARRAY['mystery'] WHERE id = $1"#)
            .bind(&user_id)
            .execute(&pool)
            .await
            .unwrap();
        let toggle = |feature: &'static str| {
            let (client, base, cookie, space) =
                (client.clone(), base.clone(), cookie.clone(), space.clone());
            async move {
                rpc_ok(
                    &client,
                    &base,
                    &cookie,
                    Some(&space),
                    "preferences/update",
                    json!({"labToggle": {"feature": feature, "enabled": true}}),
                )
                .await
            }
        };
        let (first, second) = tokio::join!(toggle("mail"), toggle("calendar"));
        assert_eq!(first["userId"], user_id);
        assert_eq!(second["userId"], user_id);
        let stored: Vec<String> = sqlx::query_scalar(r#"SELECT labs FROM "user" WHERE id = $1"#)
            .bind(&user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            stored.contains(&"mail".to_owned()),
            "mail stored: {stored:?}"
        );
        assert!(
            stored.contains(&"calendar".to_owned()),
            "calendar stored: {stored:?}"
        );
        assert!(
            stored.contains(&"mystery".to_owned()),
            "unknown name survives: {stored:?}"
        );
        let me = me_of(&client, &base, &cookie, &space).await;
        assert!(
            !me["labs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|lab| lab == "mystery"),
            "unknown name never resolves: {me}"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 4 (P1): nothing-to-update and invalid values are
/// validation answers and store nothing; avatarStyle alone saves
/// and changes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_preferences_validation() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc3-valid-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        for (what, input) in [
            ("empty input", json!({})),
            ("empty chatPreferences", json!({"chatPreferences": {}})),
            ("offset zone", json!({"timezone": "+02:00"})),
            ("65-char zone", json!({"timezone": "A".repeat(65)})),
            ("unknown locale", json!({"locale": "xx"})),
            (
                "unknown chat key",
                json!({"chatPreferences": {"streamReplies": true, "bogus": 1}}),
            ),
        ] {
            let res = rpc(
                &client,
                &base,
                Some(&cookie),
                Some(&space),
                "preferences/update",
                input,
            )
            .await;
            assert_eq!(res.status(), 400, "{what}");
        }
        let row = sqlx::query_scalar::<_, Option<String>>(
            r#"SELECT COALESCE(timezone, '') || '|' || COALESCE(locale, '') FROM "user" WHERE id = $1"#,
        )
        .bind(&user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.as_deref(), Some("|"), "nothing stored: {row:?}");

        // avatarStyle alone: accepted, nothing changes (PLAN open point).
        let before = me_of(&client, &base, &cookie, &space).await;
        let after = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "preferences/update",
            json!({"avatarStyle": "robot"}),
        )
        .await;
        assert_eq!(after, before, "avatarStyle alone changes nothing");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

async fn seed_bot(
    pool: &PgPool,
    id: &str,
    space: &str,
    user_id: &str,
    avatar_set: &str,
    pinned: bool,
) {
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt", "avatarSet", "avatarSetPinned")
           VALUES ($1, $2, $3, $1, 'blue', now(), $4, $5)"#,
    )
    .bind(id)
    .bind(space)
    .bind(user_id)
    .bind(avatar_set)
    .bind(pinned)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_thread(pool: &PgPool, id: &str, space: &str, bot_id: &str, user_id: &str) {
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId") VALUES ($1, $2, $3, $4)"#,
    )
    .bind(id)
    .bind(space)
    .bind(bot_id)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
}

fn ms_of(dt: Option<chrono::NaiveDateTime>) -> Option<i64> {
    dt.map(|dt| {
        chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(dt, chrono::Utc)
            .timestamp_millis()
    })
}

#[allow(clippy::too_many_arguments)]
async fn seed_routine(
    pool: &PgPool,
    id: &str,
    space: &str,
    bot: &str,
    user_id: &str,
    crons: &[&str],
    timezone: &str,
    next_run_at_ms: Option<i64>,
    active: bool,
    watch: Option<Value>,
    ends_at_ms: Option<i64>,
) {
    let naive = |ms: Option<i64>| {
        ms.and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
            .map(|dt| dt.naive_utc())
    };
    sqlx::query(
        r#"INSERT INTO routines
             (id, "spaceId", "botId", "userId", name, prompt, timezone, active, crons, watch, "nextRunAt", "endsAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $1, 'p', $5, $6, $7, $8, $9, $10, now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(bot)
    .bind(user_id)
    .bind(timezone)
    .bind(active)
    .bind(crons)
    .bind(watch)
    .bind(naive(next_run_at_ms))
    .bind(naive(ends_at_ms))
    .execute(pool)
    .await
    .unwrap();
}

async fn routine_row(pool: &PgPool, id: &str) -> (String, Option<i64>, Option<i64>) {
    let row = sqlx::query(r#"SELECT timezone, "nextRunAt", "endsAt" FROM routines WHERE id = $1"#)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    use sqlx::Row;
    (
        row.get("timezone"),
        ms_of(row.get("nextRunAt")),
        ms_of(row.get("endsAt")),
    )
}

/// Acceptance 5 (P2, P6): one combined update saves locale, chat
/// preferences, avatar set and zone together; a routine-write
/// failure injected mid-transaction leaves everything stored before.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_preferences_combined_update_is_atomic() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc3-atomic-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        seed_bot(&pool, "bot-atomic-1", &space, &user_id, "organic", false).await;
        seed_thread(&pool, "thread-atomic-1", &space, "bot-atomic-1", &user_id).await;
        let due = next_nine_am("Europe/Berlin", chrono::Utc::now().timestamp_millis());
        seed_routine(
            &pool,
            "routine-atomic-1",
            &space,
            "bot-atomic-1",
            &user_id,
            &["0 9 * * *"],
            "Europe/Berlin",
            Some(due),
            true,
            None,
            None,
        )
        .await;
        sqlx::query(r#"UPDATE "user" SET timezone = 'Europe/Berlin' WHERE id = $1"#)
            .bind(&user_id)
            .execute(&pool)
            .await
            .unwrap();

        // Valid combined update: everything lands together.
        let me = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "preferences/update",
            json!({
                "locale": "de",
                "botAvatarSet": "rakazo",
                "chatPreferences": {"streamReplies": true},
                "timezone": "America/New_York",
            }),
        )
        .await;
        assert_eq!(me["locale"], "de");
        assert_eq!(me["botAvatarSet"], "rakazo");
        assert_eq!(me["chatPreferences"]["streamReplies"], true);
        assert_eq!(me["timezone"], "America/New_York");
        assert_eq!(me["userId"], user_id);

        // Now inject a routine-write failure: everything stays as before.
        sqlx::query(
            r#"CREATE OR REPLACE FUNCTION fail_routine_update() RETURNS trigger
               LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected failure'; END; $$"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"CREATE TRIGGER fail_routine_update_trg BEFORE UPDATE ON routines
               FOR EACH ROW WHEN (NEW.id = 'routine-atomic-1')
               EXECUTE FUNCTION fail_routine_update()"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let failed = rpc(
            &client,
            &base,
            Some(&cookie),
            Some(&space),
            "preferences/update",
            json!({
                "locale": "ko",
                "botAvatarSet": "organic",
                "timezone": "Asia/Tokyo",
            }),
        )
        .await;
        assert_eq!(
            failed.status(),
            500,
            "injected failure surfaces as storage error"
        );
        let (tz, locale): (Option<String>, Option<String>) =
            sqlx::query_as(r#"SELECT timezone, locale FROM "user" WHERE id = $1"#)
                .bind(&user_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(tz.as_deref(), Some("America/New_York"), "zone unchanged");
        assert_eq!(locale.as_deref(), Some("de"), "locale unchanged");
        let (rtz, rnext, _) = routine_row(&pool, "routine-atomic-1").await;
        assert_eq!(rtz, "America/New_York", "routine zone unchanged");
        assert!(rnext.is_some());
        sqlx::query("DROP TRIGGER fail_routine_update_trg ON routines")
            .execute(&pool)
            .await
            .unwrap();
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 6 (Z5-Z8): the routine matrix of a zone move.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_timezone_move_routine_matrix() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let now = chrono::Utc::now().timestamp_millis();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc3-zone-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        seed_bot(&pool, "bot-zone-1", &space, &user_id, "organic", false).await;
        let due = next_nine_am("Europe/Berlin", now);
        let ends = due + 14 * 3_600_000 + 59 * 60_000 + 59_000 + 999;
        // Daily; uneven minutes; several crons; one-shot; watch;
        // inactive; ended with an end at 23:59:59.999 wall clock.
        seed_routine(
            &pool,
            "r-daily",
            &space,
            "bot-zone-1",
            &user_id,
            &["0 9 * * *"],
            "Europe/Berlin",
            Some(due),
            true,
            None,
            None,
        )
        .await;
        seed_routine(
            &pool,
            "r-uneven",
            &space,
            "bot-zone-1",
            &user_id,
            &["*/7 * * * *"],
            "Europe/Berlin",
            Some(due),
            true,
            None,
            None,
        )
        .await;
        seed_routine(
            &pool,
            "r-multi",
            &space,
            "bot-zone-1",
            &user_id,
            &["45 * * * *", "0 9 * * 1"],
            "Europe/Berlin",
            Some(due),
            true,
            None,
            None,
        )
        .await;
        seed_routine(
            &pool,
            "r-once",
            &space,
            "bot-zone-1",
            &user_id,
            &["@once"],
            "Europe/Berlin",
            Some(due),
            true,
            None,
            None,
        )
        .await;
        seed_routine(
            &pool,
            "r-watch",
            &space,
            "bot-zone-1",
            &user_id,
            &["0 9 * * *"],
            "Europe/Berlin",
            Some(due),
            true,
            Some(json!({"kind": "webhook"})),
            None,
        )
        .await;
        seed_routine(
            &pool,
            "r-inactive",
            &space,
            "bot-zone-1",
            &user_id,
            &["0 9 * * *"],
            "Europe/Berlin",
            Some(due),
            false,
            None,
            None,
        )
        .await;
        seed_routine(
            &pool,
            "r-ended",
            &space,
            "bot-zone-1",
            &user_id,
            &["0 9 * * *"],
            "Europe/Berlin",
            None,
            true,
            None,
            Some(ends),
        )
        .await;
        sqlx::query(r#"UPDATE "user" SET timezone = 'Europe/Berlin' WHERE id = $1"#)
            .bind(&user_id)
            .execute(&pool)
            .await
            .unwrap();

        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "preferences/update",
            json!({"timezone": "America/New_York"}),
        )
        .await;

        // Daily west: first 09:00 New York (≈ due + 6h in winter).
        let (tz, next, _) = routine_row(&pool, "r-daily").await;
        assert_eq!(tz, "America/New_York");
        assert_eq!(
            wall_of("America/New_York", next.unwrap()) % 86_400_000,
            9 * 3_600_000,
            "09:00 wall clock in New York"
        );
        assert_eq!(
            next,
            Some(wall_instant(
                "America/New_York",
                wall_of("Europe/Berlin", due)
            ))
        );
        // Uneven minutes keep the instant.
        let (tz, next, _) = routine_row(&pool, "r-uneven").await;
        assert_eq!((tz.as_str(), next), ("America/New_York", Some(due)));
        // Several crons: the next :45 in New York after due-1ms.
        let (tz, next, _) = routine_row(&pool, "r-multi").await;
        assert_eq!(tz, "America/New_York");
        assert_eq!(next, Some(due + 45 * 60_000), "next :45 after due");
        // One-shot, watch and inactive keep their instant, relabeled.
        for id in ["r-once", "r-watch", "r-inactive"] {
            let (tz, next, _) = routine_row(&pool, id).await;
            assert_eq!((tz.as_str(), next), ("America/New_York", Some(due)), "{id}");
        }
        // Ended: still nothing pending; the end kept its wall clock
        // and its .999 milliseconds.
        let (tz, next, ends_after) = routine_row(&pool, "r-ended").await;
        assert_eq!(tz, "America/New_York");
        assert_eq!(next, None);
        assert_eq!(
            ends_after,
            Some(ends + 6 * 3_600_000),
            "end moved +6h, ms kept"
        );

        // East: a second account moves Berlin → Tokyo.
        let (user2, cookie2) =
            signup(&client, &base, &format!("acc3-zone2-{run}@example.com")).await;
        let space2 = space_of(&pool, &user2).await;
        seed_bot(&pool, "bot-zone-2", &space2, &user2, "organic", false).await;
        seed_routine(
            &pool,
            "r-tokyo",
            &space2,
            "bot-zone-2",
            &user2,
            &["0 9 * * *"],
            "Europe/Berlin",
            Some(due),
            true,
            None,
            None,
        )
        .await;
        sqlx::query(r#"UPDATE "user" SET timezone = 'Europe/Berlin' WHERE id = $1"#)
            .bind(&user2)
            .execute(&pool)
            .await
            .unwrap();
        rpc_ok(
            &client,
            &base,
            &cookie2,
            Some(&space2),
            "preferences/update",
            json!({"timezone": "Asia/Tokyo"}),
        )
        .await;
        let (tz, next, _) = routine_row(&pool, "r-tokyo").await;
        assert_eq!(tz, "Asia/Tokyo");
        assert_eq!(
            next,
            Some(wall_instant("Asia/Tokyo", wall_of("Europe/Berlin", due))),
            "carried 09:00 wall clock in Tokyo"
        );

        // Clock-change day: Berlin → London across the spring
        // changeover (2027-03-28): due 09:00 Berlin (CEST) lands at
        // 09:00 London (BST) that morning.
        let (user3, cookie3) =
            signup(&client, &base, &format!("acc3-zone3-{run}@example.com")).await;
        let space3 = space_of(&pool, &user3).await;
        seed_bot(&pool, "bot-zone-3", &space3, &user3, "organic", false).await;
        let mar28_wall = chrono::NaiveDate::from_ymd_opt(2027, 3, 28)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        let due3 = wall_instant("Europe/Berlin", mar28_wall);
        seed_routine(
            &pool,
            "r-london",
            &space3,
            "bot-zone-3",
            &user3,
            &["0 9 * * *"],
            "Europe/Berlin",
            Some(due3),
            true,
            None,
            None,
        )
        .await;
        sqlx::query(r#"UPDATE "user" SET timezone = 'Europe/Berlin' WHERE id = $1"#)
            .bind(&user3)
            .execute(&pool)
            .await
            .unwrap();
        rpc_ok(
            &client,
            &base,
            &cookie3,
            Some(&space3),
            "preferences/update",
            json!({"timezone": "Europe/London"}),
        )
        .await;
        let (tz, next, _) = routine_row(&pool, "r-london").await;
        assert_eq!(tz, "Europe/London");
        assert_eq!(
            wall_of("Europe/London", next.unwrap()) % 86_400_000,
            9 * 3_600_000,
            "09:00 wall clock in London on the changeover day"
        );
        assert_eq!(next, Some(wall_instant("Europe/London", mar28_wall)));
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 7 (Z3, Z10): a move spanning two spaces signals both
/// spaces and wakes the retimed routines; routines in another zone
/// and another person's stay untouched.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_timezone_move_two_spaces() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let now = chrono::Utc::now().timestamp_millis();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc3-two-{run}@example.com")).await;
        let space_a = space_of(&pool, &user_id).await;
        let space_b = second_space(&pool, &user_id, &run).await;
        let (other_id, _other_cookie) =
            signup(&client, &base, &format!("acc3-two-o-{run}@example.com")).await;
        seed_bot(&pool, "bot-two-a", &space_a, &user_id, "organic", false).await;
        seed_bot(&pool, "bot-two-b", &space_b, &user_id, "organic", false).await;
        seed_bot(&pool, "bot-two-o", &space_a, &other_id, "organic", false).await;
        let due = next_nine_am("Europe/Berlin", now);
        seed_routine(&pool, "r-two-a", &space_a, "bot-two-a", &user_id, &["0 9 * * *"], "Europe/Berlin", Some(due), true, None, None).await;
        seed_routine(&pool, "r-two-b", &space_b, "bot-two-b", &user_id, &["0 9 * * *"], "Europe/Berlin", Some(due), true, None, None).await;
        seed_routine(&pool, "r-two-u", &space_a, "bot-two-a", &user_id, &["0 9 * * *"], "UTC", Some(due), true, None, None).await;
        seed_routine(&pool, "r-two-o", &space_a, "bot-two-o", &other_id, &["0 9 * * *"], "Europe/Berlin", Some(due), true, None, None).await;
        sqlx::query(r#"UPDATE "user" SET timezone = 'Europe/Berlin' WHERE id = $1"#)
            .bind(&user_id)
            .execute(&pool)
            .await
            .unwrap();

        let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
            .await
            .unwrap();
        listener.listen("rakazo_events").await.unwrap();

        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space_a),
            "preferences/update",
            json!({"timezone": "America/New_York"}),
        )
        .await;

        for space in [&space_a, &space_b] {
            let mut seen = false;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline && !seen {
                if let Ok(Ok(note)) = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    listener.recv(),
                )
                .await
                {
                    let payload: Value = serde_json::from_str(note.payload()).unwrap();
                    if payload["topic"] == format!("space-changes:{space}")
                        && payload["payload"] == "routines"
                    {
                        seen = true;
                    }
                }
            }
            assert!(seen, "routines signal for {space}");
        }

        for id in ["r-two-a", "r-two-b"] {
            let (tz, next, _) = routine_row(&pool, id).await;
            assert_eq!(tz, "America/New_York", "{id}");
            assert_eq!(
                wall_of("America/New_York", next.unwrap()) % 86_400_000,
                9 * 3_600_000,
                "{id} at 09:00 New York"
            );
        }
        let (tz, next, _) = routine_row(&pool, "r-two-u").await;
        assert_eq!((tz.as_str(), next), ("UTC", Some(due)), "other zone untouched");
        let (tz, next, _) = routine_row(&pool, "r-two-o").await;
        assert_eq!(
            (tz.as_str(), next),
            ("Europe/Berlin", Some(due)),
            "another person's routine untouched"
        );

        // Both retimed routines were woken in the job table.
        for id in ["r-two-a", "r-two-b"] {
            let jobs: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM rakazo_jobs WHERE task = 'routine.wakeup' AND payload::text LIKE $1",
            )
            .bind(format!("%{id}%"))
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(jobs, 1, "wakeup enqueued for {id}");
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 8 (Z2): moving to no zone and from no zone moves no
/// routine (the account row still saves).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_timezone_move_to_and_from_null() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let now = chrono::Utc::now().timestamp_millis();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc3-null-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        seed_bot(&pool, "bot-null-1", &space, &user_id, "organic", false).await;
        let due = next_nine_am("Europe/Berlin", now);
        seed_routine(
            &pool,
            "r-null",
            &space,
            "bot-null-1",
            &user_id,
            &["0 9 * * *"],
            "Europe/Berlin",
            Some(due),
            true,
            None,
            None,
        )
        .await;

        // From no zone: setting the first zone moves nothing.
        let me = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "preferences/update",
            json!({"timezone": "Europe/Berlin"}),
        )
        .await;
        assert_eq!(me["timezone"], "Europe/Berlin");
        let (tz, next, _) = routine_row(&pool, "r-null").await;
        assert_eq!((tz.as_str(), next), ("Europe/Berlin", Some(due)));

        // To no zone: the routine keeps its zone and its instant.
        let me = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "preferences/update",
            json!({"timezone": null}),
        )
        .await;
        assert_eq!(me["timezone"], Value::Null);
        let (tz, next, _) = routine_row(&pool, "r-null").await;
        assert_eq!((tz.as_str(), next), ("Europe/Berlin", Some(due)));
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 9 (P5): the restyle pass restyles only the person's
/// unpinned bots (in every space), appends one bot.updated event
/// per thread, and a racing second save wins for every bot.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_preferences_bot_restyle() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc3-style-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        let space2 = second_space(&pool, &user_id, &run).await;
        let (other_id, _other_cookie) =
            signup(&client, &base, &format!("acc3-style-o-{run}@example.com")).await;
        let org = org_of(&pool, &space).await;
        add_member(&pool, &other_id, &org, &space, &run).await;

        seed_bot(&pool, "bot-style-1", &space, &user_id, "rakazo", false).await;
        seed_thread(&pool, "thread-style-1", &space, "bot-style-1", &user_id).await;
        seed_bot(&pool, "bot-style-pinned", &space, &user_id, "rakazo", true).await;
        seed_thread(
            &pool,
            "thread-style-p",
            &space,
            "bot-style-pinned",
            &user_id,
        )
        .await;
        seed_bot(&pool, "bot-style-other", &space, &other_id, "rakazo", false).await;
        seed_thread(
            &pool,
            "thread-style-o",
            &space,
            "bot-style-other",
            &other_id,
        )
        .await;
        seed_bot(&pool, "bot-style-2", &space2, &user_id, "rakazo", false).await;
        seed_thread(&pool, "thread-style-2", &space2, "bot-style-2", &user_id).await;
        // A bot without a thread is skipped.
        seed_bot(
            &pool,
            "bot-style-nothread",
            &space,
            &user_id,
            "rakazo",
            false,
        )
        .await;

        let me = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "preferences/update",
            json!({"botAvatarSet": "organic"}),
        )
        .await;
        assert_eq!(me["botAvatarSet"], "organic");

        let avatar_of = |pool: &PgPool, bot: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(r#"SELECT "avatarSet" FROM bots WHERE id = $1"#)
                    .bind(bot)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(avatar_of(&pool, "bot-style-1").await, "organic");
        assert_eq!(avatar_of(&pool, "bot-style-2").await, "organic");
        assert_eq!(
            avatar_of(&pool, "bot-style-pinned").await,
            "rakazo",
            "pinned keeps its set"
        );
        assert_eq!(
            avatar_of(&pool, "bot-style-other").await,
            "rakazo",
            "another member's bot untouched"
        );
        assert_eq!(
            avatar_of(&pool, "bot-style-nothread").await,
            "rakazo",
            "no thread, skipped"
        );

        for bot in ["bot-style-1", "bot-style-2"] {
            let events: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM events WHERE \"botId\" = $1 AND type = 'bot.updated'",
            )
            .bind(bot)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(events, 1, "one bot.updated event for {bot}");
        }

        // Racing saves with the other set: whatever the user row
        // ends at, every restylable bot ends there too.
        for i in 0..25 {
            let bot = format!("bot-race-{i}");
            let thread = format!("thread-race-{i}");
            seed_bot(&pool, &bot, &space, &user_id, "rakazo", false).await;
            seed_thread(&pool, &thread, &space, &bot, &user_id).await;
        }
        sqlx::query(r#"UPDATE "user" SET "botAvatarSet" = 'rakazo' WHERE id = $1"#)
            .bind(&user_id)
            .execute(&pool)
            .await
            .unwrap();
        let save = |set: &'static str| {
            let (client, base, cookie, space) =
                (client.clone(), base.clone(), cookie.clone(), space.clone());
            async move {
                rpc_ok(
                    &client,
                    &base,
                    &cookie,
                    Some(&space),
                    "preferences/update",
                    json!({"botAvatarSet": set}),
                )
                .await
            }
        };
        let (first, second) = tokio::join!(save("organic"), save("rakazo"));
        let _ = (first, second);
        let final_set: String =
            sqlx::query_scalar(r#"SELECT "botAvatarSet" FROM "user" WHERE id = $1"#)
                .bind(&user_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let stray: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM bots
               WHERE "userId" = $1 AND NOT "avatarSetPinned" AND "avatarSet" <> $2"#,
        )
        .bind(&user_id)
        .bind(&final_set)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            stray, 0,
            "every unpinned bot carries the final set {final_set}"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 10 (A1): adoptTimezone sets the zone once; the
/// second call changes nothing and signals nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_preferences_adopt_timezone_twice() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc3-adopt-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        let topic = format!("space-changes:preferences:{user_id}");
        let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
            .await
            .unwrap();
        listener.listen("rakazo_events").await.unwrap();

        let first = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "preferences/adoptTimezone",
            json!({"timezone": "Europe/Berlin"}),
        )
        .await;
        assert_eq!(first["timezone"], "Europe/Berlin");
        // One preferences signal for the adopt that changed something.
        let mut seen = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !seen {
            if let Ok(Ok(note)) =
                tokio::time::timeout(std::time::Duration::from_millis(500), listener.recv()).await
            {
                let payload: Value = serde_json::from_str(note.payload()).unwrap();
                seen = payload["topic"] == topic;
            }
        }
        assert!(seen, "adopt signals preferences once");

        let second = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "preferences/adoptTimezone",
            json!({"timezone": "Asia/Tokyo"}),
        )
        .await;
        assert_eq!(
            second["timezone"], "Europe/Berlin",
            "second adopt changes nothing"
        );
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        let mut extra = false;
        while let Ok(Ok(note)) =
            tokio::time::timeout(std::time::Duration::from_millis(200), listener.recv()).await
        {
            let payload: Value = serde_json::from_str(note.payload()).unwrap();
            if payload["topic"] == topic {
                extra = true;
            }
        }
        assert!(!extra, "no signal for the no-op adopt");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 11: signed out is 401 for all three procedures.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_me_signed_out() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        for (procedure, input) in [
            ("me", json!({})),
            ("preferences/update", json!({"locale": "de"})),
            (
                "preferences/adoptTimezone",
                json!({"timezone": "Europe/Berlin"}),
            ),
        ] {
            let res = rpc(&client, &base, None, None, procedure, input).await;
            assert_eq!(res.status(), 401, "signed out {procedure}");
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 12 (M3, M4): bad upload/nav env refuses the router
/// build with the TS texts. Run alone (the settings read once per
/// process): `cargo test --test pg_me_preferences_acceptance
/// pg_me_bad_env_refuses_start -- --ignored --test-threads=1`.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_me_bad_env_refuses_start() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let build = |pool: PgPool, url: String| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rakazo_api::app::live_router(rakazo_api::app::AppState {
                    database_url: Some(url),
                    pool: Some(pool),
device_hub: None,
paired_computers: None,
                })
            }))
        };
        for (key, value, needle) in [
            ("MAX_UPLOAD_SIZE_MB", "abc", "MAX_UPLOAD_SIZE_MB must be a positive integer number of MiB within the safe byte range"),
            ("MAX_ATTACHMENTS_PER_MESSAGE", "0", "MAX_ATTACHMENTS_PER_MESSAGE must be an integer from 1 to 100"),
            ("RAKAZO_NAV_LINKS", "not json", "RAKAZO_NAV_LINKS must be a JSON array"),
            (
                "RAKAZO_NAV_LINKS",
                r#"[{"id":"x","label":"X","path":"/api"}]"#,
                "Invalid RAKAZO_NAV_LINKS: ",
            ),
        ] {
            // SAFETY: this test owns its process environment.
            unsafe { std::env::set_var(key, value) };
            let built = build(pool.clone(), url.clone());
            let payload = built.expect_err(&format!("{key}={value} refuses the start"));
            let message = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_default();
            assert!(
                message.contains(needle),
                "{key}={value}: panic carries {needle:?}, got {message:?}"
            );
            // Each bad value must be the one that trips; reset for the next.
            unsafe { std::env::remove_var(key) };
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}
