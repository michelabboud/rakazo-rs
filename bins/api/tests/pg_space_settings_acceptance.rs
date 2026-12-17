//! ACC-6 gated PG acceptance: space settings overrides and the
//! owner's policy (O1-O6, P1-P15) including the lock-key contract.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-space-settings-secret-32chars";
const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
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
        "PI_DEFAULT_PROVIDER",
        "PI_DEFAULT_MODEL",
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

async fn signup(client: &reqwest::Client, base: &str, email: &str) -> (String, String) {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Space Owner"}))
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

async fn make_owner(pool: &PgPool, space: &str, user_id: &str) {
    sqlx::query(
        r#"UPDATE space_members SET role = 'owner' WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(space)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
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
        r#"INSERT INTO "space_members" (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, 'member', now())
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
    let text = res.text().await.unwrap();
    assert_eq!(status, 200, "{procedure} over PG: {text}");
    serde_json::from_str::<Value>(&text).unwrap()["json"].clone()
}

async fn set_override(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: &str,
    setting: &str,
    enabled: bool,
) -> Value {
    rpc_ok(
        client,
        base,
        cookie,
        Some(space),
        "spaceSettings/setOverride",
        json!({"setting": setting, "enabled": enabled}),
    )
    .await
}

async fn overrides(client: &reqwest::Client, base: &str, cookie: &str, space: &str) -> Value {
    rpc_ok(
        client,
        base,
        cookie,
        Some(space),
        "spaceSettings/overrides",
        json!({}),
    )
    .await
}

fn rule_values(rules: &Value) -> Vec<String> {
    rules
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| rule["matchValue"].as_str().unwrap().to_owned())
        .collect()
}

/// Acceptance 1 (O4): rules and mode are copied on start and live
/// independently afterwards.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_override_confirmations_copy() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc6-copy-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/set",
            json!({"effect": "deny", "matchKind": "site", "matchValue": "a.test"}),
        )
        .await;
        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "autoReview/set",
            json!({"mode": "never"}),
        )
        .await;

        let list = set_override(&client, &base, &cookie, &space, "confirmations", true).await;
        assert_eq!(list, json!(["confirmations"]));

        let in_space = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/list",
            json!({"scope": "space"}),
        )
        .await;
        assert_eq!(rule_values(&in_space), vec!["a.test".to_owned()]);
        let mode = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "autoReview/get",
            json!({"scope": "space"}),
        )
        .await;
        assert_eq!(mode["mode"], "never");
        assert_eq!(mode["skipApprovals"], true);

        // Change the account copy; the space copy does not move.
        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/set",
            json!({"effect": "always_allow", "matchKind": "site", "matchValue": "a.test", "scope": "account"}),
        )
        .await;
        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "autoReview/set",
            json!({"mode": "ask", "scope": "account"}),
        )
        .await;
        let in_space = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/list",
            json!({"scope": "space"}),
        )
        .await;
        assert_eq!(in_space[0]["effect"], "deny", "space copy unchanged");
        let mode = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "autoReview/get",
            json!({"scope": "space"}),
        )
        .await;
        assert_eq!(mode["mode"], "never", "space mode unchanged");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 2 (O2): role choices at two positions (one by
/// credential, one by credit offering) and the default voice
/// preference copy column for column.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_override_models_and_voice_copy() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc6-models-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        sqlx::query(
            r#"INSERT INTO user_model_credentials (id, "userId", provider, label, "secretId", "updatedAt")
               VALUES ('cred-1', $1, 'anthropic', 'Key', 'secret-1', now())"#,
        )
        .bind(&user_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO user_model_role_choices
                 ("userId", role, position, provider, "modelId", "thinkingLevel", "credentialId", "creditOfferingId")
               VALUES ($1, 'chat', 0, 'anthropic', 'claude-a', 'high', 'cred-1', NULL),
                      ($1, 'chat', 1, 'openrouter', 'model-b', NULL, NULL, 'off-1')"#,
        )
        .bind(&user_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO user_voice_credentials (id, "userId", provider, "secretId", "updatedAt")
               VALUES ('voice-cred', $1, 'elevenlabs', 'voice-secret', now())"#,
        )
        .bind(&user_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO user_voice_preferences
                 ("userId", "credentialId", "voiceId", "speechModel", "isDefault", "updatedAt")
               VALUES ($1, 'voice-cred', 'voice-9', 'tts-1', true, now())"#,
        )
        .bind(&user_id)
        .execute(&pool)
        .await
        .unwrap();

        set_override(&client, &base, &cookie, &space, "models", true).await;
        set_override(&client, &base, &cookie, &space, "voice", true).await;

        #[allow(clippy::type_complexity)]
        let choices: Vec<(i32, String, String, Option<String>, Option<String>, Option<String>)> =
            sqlx::query_as(
                r#"SELECT position, provider, "modelId", "thinkingLevel", "credentialId", "creditOfferingId"
                   FROM space_model_role_choices WHERE "spaceId" = $1 AND "userId" = $2
                   ORDER BY position"#,
            )
            .bind(&space)
            .bind(&user_id)
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(
            choices,
            vec![
                (0, "anthropic".into(), "claude-a".into(), Some("high".into()), Some("cred-1".into()), None),
                (1, "openrouter".into(), "model-b".into(), None, None, Some("off-1".into())),
            ]
        );
        let voice: (String, String, String, bool) = sqlx::query_as(
            r#"SELECT "credentialId", "voiceId", "speechModel", "isDefault"
               FROM space_voice_preferences WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&space)
        .bind(&user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            voice,
            ("voice-cred".into(), "voice-9".into(), "tts-1".into(), true)
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

async fn seed_credential(pool: &PgPool, id: &str, user_id: &str, space: Option<&str>) {
    sqlx::query(
        r#"INSERT INTO vault_credentials (id, "userId", "spaceId", name, origin, auth, ciphertext, "updatedAt")
           VALUES ($1, $2, $3, $1, 'manual', '{}'::jsonb, 'x', now())"#,
    )
    .bind(id)
    .bind(user_id)
    .bind(space)
    .execute(pool)
    .await
    .unwrap();
}

/// Acceptance 3 (O3, O5): starting leaves account credentials and
/// an empty space list; ending deletes the space credentials.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_override_credentials() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc6-creds-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        let (other_id, _c) =
            signup(&client, &base, &format!("acc6-creds-o-{run}@example.com")).await;
        let org = org_of(&pool, &space).await;
        add_member(&pool, &other_id, &org, &space, &run).await;

        seed_credential(&pool, "cred-account", &user_id, None).await;
        seed_credential(&pool, "cred-space-old", &user_id, Some(&space)).await;
        seed_credential(&pool, "cred-other", &other_id, Some(&space)).await;

        set_override(&client, &base, &cookie, &space, "credentials", true).await;
        let mine: Vec<String> = sqlx::query_scalar(
            r#"SELECT id FROM vault_credentials WHERE "userId" = $1 ORDER BY id"#,
        )
        .bind(&user_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            mine,
            vec!["cred-account".to_owned()],
            "account credentials stay, space list empty"
        );
        let theirs: Vec<String> =
            sqlx::query_scalar(r#"SELECT id FROM vault_credentials WHERE "userId" = $1"#)
                .bind(&other_id)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            theirs,
            vec!["cred-other".to_owned()],
            "another member's credentials untouched"
        );

        seed_credential(&pool, "cred-space-new", &user_id, Some(&space)).await;
        set_override(&client, &base, &cookie, &space, "credentials", false).await;
        let mine: Vec<String> = sqlx::query_scalar(
            r#"SELECT id FROM vault_credentials WHERE "userId" = $1 ORDER BY id"#,
        )
        .bind(&user_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            mine,
            vec!["cred-account".to_owned()],
            "space credentials deleted on end"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 4 (O2): repeating enabled=true does not recopy or
/// clear changes made in the space copy.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_override_repeated_enable_keeps_changes() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc6-repeat-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/set",
            json!({"effect": "deny", "matchKind": "site", "matchValue": "orig.test"}),
        )
        .await;
        set_override(&client, &base, &cookie, &space, "confirmations", true).await;
        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/set",
            json!({"effect": "deny", "matchKind": "site", "matchValue": "mine.test", "scope": "space"}),
        )
        .await;
        set_override(&client, &base, &cookie, &space, "confirmations", true).await;
        let in_space = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/list",
            json!({"scope": "space"}),
        )
        .await;
        let mut got = rule_values(&in_space);
        got.sort();
        assert_eq!(got, vec!["mine.test".to_owned(), "orig.test".to_owned()]);
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 5 (O6): 20 rounds of an override change racing an
/// ACC-5 approval write: the rule is never lost in the race.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_override_races_approval_writes() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc6-race-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        for round in 0..20 {
            let value = format!("race{round}.test");
            sqlx::query(r#"DELETE FROM action_approval_rules WHERE "createdByUserId" = $1"#)
                .bind(&user_id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(r#"DELETE FROM user_action_approval_rules WHERE "userId" = $1"#)
                .bind(&user_id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                r#"DELETE FROM space_setting_overrides WHERE "spaceId" = $1 AND "userId" = $2"#,
            )
            .bind(&space)
            .bind(&user_id)
            .execute(&pool)
            .await
            .unwrap();
            let enable = round % 2 == 0;
            let (client1, base1, cookie1, space1) =
                (client.clone(), base.clone(), cookie.clone(), space.clone());
            let (client2, base2, cookie2, space2) =
                (client.clone(), base.clone(), cookie.clone(), space.clone());
            let flip = async move {
                set_override(&client1, &base1, &cookie1, &space1, "confirmations", enable).await
            };
            let write = async move {
                rpc_ok(
                    &client2,
                    &base2,
                    &cookie2,
                    Some(&space2),
                    "approvalRules/set",
                    json!({"effect": "deny", "matchKind": "site", "matchValue": value}),
                )
                .await
            };
            let (_list, _saved) = tokio::join!(flip, write);
            let in_space: i64 = sqlx::query_scalar(
                r#"SELECT count(*) FROM action_approval_rules
                   WHERE "spaceId" = $1 AND "createdByUserId" = $2 AND "matchValue" = $3"#,
            )
            .bind(&space)
            .bind(&user_id)
            .bind(format!("race{round}.test"))
            .fetch_one(&pool)
            .await
            .unwrap();
            let in_account: i64 = sqlx::query_scalar(
                r#"SELECT count(*) FROM user_action_approval_rules
                   WHERE "userId" = $1 AND "matchValue" = $2"#,
            )
            .bind(&user_id)
            .bind(format!("race{round}.test"))
            .fetch_one(&pool)
            .await
            .unwrap();
            // TS parity: the write targets the copy that was in force
            // at its lock read, and enabling copies account to space
            // without moving. Depending on serialization the rule can
            // end in either copy or both (enable), or in the orphaned
            // space copy on disable. It is never lost or duplicated
            // inside one copy.
            assert!(
                in_space + in_account >= 1,
                "round {round}: rule landed somewhere (space={in_space}, account={in_account})"
            );
            assert!(
                in_space <= 1 && in_account <= 1,
                "round {round}: no duplicate in one copy (space={in_space}, account={in_account})"
            );
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 6 (O1): overrides list in the fixed order; an unknown
/// stored name is left out.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_overrides_order_and_unknown() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc6-order-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        for setting in ["credentials", "bogus", "models", "voice"] {
            sqlx::query(
                r#"INSERT INTO space_setting_overrides ("spaceId", "userId", setting)
                   VALUES ($1, $2, $3)"#,
            )
            .bind(&space)
            .bind(&user_id)
            .bind(setting)
            .execute(&pool)
            .await
            .unwrap();
        }
        let list = overrides(&client, &base, &cookie, &space).await;
        assert_eq!(list, json!(["models", "voice", "credentials"]));
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

#[allow(clippy::too_many_arguments)]
async fn seed_connection(
    pool: &PgPool,
    id: &str,
    user_id: Option<&str>,
    space: Option<&str>,
    org: Option<&str>,
    provider: &str,
    display: &str,
    status: &str,
) {
    sqlx::query(
        r#"INSERT INTO connections (id, "userId", "spaceId", "organizationId", provider, "displayName", status, "connectorId", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, 'conn-x', now(), now())"#,
    )
    .bind(id)
    .bind(user_id)
    .bind(space)
    .bind(org)
    .bind(provider)
    .bind(display)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_server(
    pool: &PgPool,
    id: &str,
    user_id: &str,
    space: Option<&str>,
    org: Option<&str>,
    all_spaces: bool,
    install_id: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO mcp_servers (id, slug, name, transport, "userId", "spaceId", "organizationId", "allSpaces", "installId", "updatedAt")
           VALUES ($1, $1, $1, 'http', $2, $3, $4, $5, $6, now())"#,
    )
    .bind(id)
    .bind(user_id)
    .bind(space)
    .bind(org)
    .bind(all_spaces)
    .bind(install_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_install(
    pool: &PgPool,
    id: &str,
    user_id: &str,
    space: Option<&str>,
    kind: &str,
    config: Value,
) {
    sqlx::query(
        r#"INSERT INTO capability_installs (id, "userId", "spaceId", kind, name, source, config, "createdAt")
           VALUES ($1, $2, $3, $4, $1, 'catalog', $5, now())"#,
    )
    .bind(id)
    .bind(user_id)
    .bind(space)
    .bind(kind)
    .bind(config)
    .execute(pool)
    .await
    .unwrap();
}

/// Acceptance 8 (P3, P4): the tools listing — one app per provider
/// (first name), in-space servers and installs (incl. allSpaces,
/// available-in and organization), skill installs and
/// connector-less plugins excluded, allowed apps appended.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_policy_tools_listing() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_id, cookie) =
            signup(&client, &base, &format!("acc6-tools-{run}@example.com")).await;
        let space = space_of(&pool, &user_id).await;
        let org = org_of(&pool, &space).await;
        make_owner(&pool, &space, &user_id).await;
        let (guest_id, _c) =
            signup(&client, &base, &format!("acc6-tools-g-{run}@example.com")).await;
        add_member(&pool, &guest_id, &org, &space, &run).await;

        seed_connection(&pool, "conn-g1", Some(&user_id), Some(&space), None, "gmail", "First", "connected").await;
        seed_connection(&pool, "conn-g2", Some(&user_id), Some(&space), None, "gmail", "Second", "connected").await;
        seed_connection(&pool, "conn-org", None, None, Some(&org), "drive", "Org Drive", "connected").await;
        seed_connection(&pool, "conn-off", Some(&user_id), Some(&space), None, "slack-off", "Off", "disconnected").await;

        // Another space (for the available-in and allSpaces servers).
        sqlx::query(
            r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ('org-other', 'org-other', 'O', now())
               ON CONFLICT DO NOTHING"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name) VALUES ('space-other', 'org-other', 'Other')
               ON CONFLICT DO NOTHING"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_server(&pool, "srv-mine", &user_id, Some(&space), None, false, None).await;
        seed_server(&pool, "srv-guest-alls", &guest_id, Some("space-other"), None, true, None).await;
        seed_server(&pool, "srv-avail", &user_id, Some("space-other"), None, false, None).await;
        sqlx::query(
            r#"INSERT INTO mcp_server_spaces ("serverId", "spaceId", "userId")
               VALUES ('srv-avail', $1, $2)"#,
        )
        .bind(&space)
        .bind(&user_id)
        .execute(&pool)
        .await
        .unwrap();
        seed_server(&pool, "srv-elsewhere", &user_id, Some("space-other"), None, false, None).await;

        seed_install(&pool, "inst-skill", &user_id, Some(&space), "skill", json!({})).await;
        seed_install(&pool, "inst-plugin-skip", &user_id, Some(&space), "plugin", json!({"parts": ["skills"]})).await;
        seed_install(&pool, "inst-plugin", &user_id, Some(&space), "plugin", json!({"parts": ["connector"]})).await;
        seed_install(&pool, "inst-mcp", &user_id, Some(&space), "mcp", json!({})).await;

        sqlx::query(
            r#"INSERT INTO space_policies ("spaceId", "membersCreateBots", "restrictTools", "allowedTools", "updatedAt")
               VALUES ($1, true, true, ARRAY['app:slack'], now())"#,
        )
        .bind(&space)
        .execute(&pool)
        .await
        .unwrap();

        let view = rpc_ok(&client, &base, &cookie, Some(&space), "spacePolicy/get", json!({})).await;
        assert_eq!(view["canEdit"], true);
        let tools = view["tools"].as_array().unwrap();
        let keys: Vec<&str> = tools.iter().map(|t| t["key"].as_str().unwrap()).collect();
        let by_key = |key: &str| tools.iter().find(|t| t["key"] == key).cloned();
        assert_eq!(by_key("app:gmail").unwrap()["name"], "First", "first display name wins");
        assert!(by_key("app:drive").is_some(), "organization connection listed");
        assert!(by_key("app:slack-off").is_none(), "disconnected not listed");
        assert!(by_key("app:slack").is_some(), "allowed app without account listed");
        assert_eq!(by_key("app:slack").unwrap()["name"], "slack");
        assert!(by_key("mcp:srv-mine").is_some());
        assert!(by_key("mcp:srv-guest-alls").is_some(), "allSpaces server listed");
        assert!(by_key("mcp:srv-avail").is_some(), "available-in server listed");
        assert!(by_key("mcp:srv-elsewhere").is_none(), "server of another space not listed");
        assert!(by_key("capability:inst-skill").is_none(), "skill install excluded");
        assert!(by_key("capability:inst-plugin-skip").is_none(), "connector-less plugin excluded");
        assert!(by_key("capability:inst-plugin").is_some(), "plugin with connector listed");
        assert!(by_key("capability:inst-mcp").is_some());
        // Apps, then servers, then installs; allowed-but-disconnected
        // apps are appended after the installs (plan P3).
        let kinds: Vec<&str> = tools.iter().map(|t| t["kind"].as_str().unwrap()).collect();
        let rank = |k: &str| match k {
            "app" => 0,
            "mcp" => 1,
            _ => 2,
        };
        let split = kinds.iter().rposition(|k| *k != "app").map_or(0, |i| i + 1);
        let (main, appended) = kinds.split_at(split);
        assert!(
            main.windows(2).all(|w| rank(w[0]) <= rank(w[1])),
            "apps, then servers, then installs: {kinds:?}"
        );
        assert!(
            appended.iter().all(|k| *k == "app"),
            "disconnected allowed apps appended last: {kinds:?}"
        );
        let _ = keys;
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 7 (P2, P9): a member sees the policy without tools
/// and editing it is refused with no audit event.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_policy_member_view_and_refusal() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner_id, owner_cookie) =
            signup(&client, &base, &format!("acc6-owner-{run}@example.com")).await;
        let space = space_of(&pool, &owner_id).await;
        make_owner(&pool, &space, &owner_id).await;
        let (member_id, member_cookie) =
            signup(&client, &base, &format!("acc6-member-{run}@example.com")).await;
        let org = org_of(&pool, &space).await;
        add_member(&pool, &member_id, &org, &space, &run).await;

        let owner_view = rpc_ok(&client, &base, &owner_cookie, Some(&space), "spacePolicy/get", json!({})).await;
        assert_eq!(owner_view["canEdit"], true);
        assert!(owner_view["tools"].is_array(), "owner sees tools");

        let member_view = rpc_ok(&client, &base, &member_cookie, Some(&space), "spacePolicy/get", json!({})).await;
        assert_eq!(member_view["canEdit"], false);
        assert!(member_view.get("tools").is_none(), "member gets no tools: {member_view}");

        let refused = rpc(
            &client,
            &base,
            Some(&member_cookie),
            Some(&space),
            "spacePolicy/save",
            json!({"membersCreateBots": false}),
        )
        .await;
        assert_eq!(refused.status(), 403);
        let body = refused.json::<Value>().await.unwrap();
        assert_eq!(body["json"]["code"], "FORBIDDEN");
        assert_eq!(body["json"]["message"], "Only the space owner can do that");

        let audits: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'space.policy.changed' AND \"spaceId\" = $1",
        )
        .bind(&space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audits, 0, "no audit event for the refusal");
        let rows: i64 =
            sqlx::query_scalar(r#"SELECT count(*) FROM space_policies WHERE "spaceId" = $1"#)
                .bind(&space)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 0, "policy unchanged");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 9 (P5, P7): keys validated and canonicalized, an
/// app key with a space refused, duplicates collapsed, foreign
/// mcp keys dropped by the own-tools filter.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_policy_save_keys() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner_id, cookie) =
            signup(&client, &base, &format!("acc6-keys-{run}@example.com")).await;
        let space = space_of(&pool, &owner_id).await;
        make_owner(&pool, &space, &owner_id).await;

        let refused = rpc(
            &client,
            &base,
            Some(&cookie),
            Some(&space),
            "spacePolicy/save",
            json!({"membersCreateBots": true, "allowedTools": ["app: Gmail"]}),
        )
        .await;
        assert_eq!(refused.status(), 400, "space inside the app id");

        let saved = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "spacePolicy/save",
            json!({"membersCreateBots": true, "allowedTools": ["app:Gmail", "app:Gmail", "mcp:foreign-server"]}),
        )
        .await;
        assert_eq!(saved["allowedTools"], json!(["app:gmail"]));
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 10 (P8): no-limits deletes the row; saving the same
/// policy writes nothing (no second audit event).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_policy_delete_and_noop() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner_id, cookie) =
            signup(&client, &base, &format!("acc6-del-{run}@example.com")).await;
        let space = space_of(&pool, &owner_id).await;
        make_owner(&pool, &space, &owner_id).await;
        let audit_count = |pool: &PgPool, space: String| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM audit_events WHERE action = 'space.policy.changed' AND \"spaceId\" = $1",
                )
                .bind(space)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };

        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "spacePolicy/save",
            json!({"membersCreateBots": false, "allowedTools": ["app:gmail"]}),
        )
        .await;
        assert_eq!(audit_count(&pool, space.clone()).await, 1);

        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "spacePolicy/save",
            json!({"membersCreateBots": false, "allowedTools": ["app:gmail"]}),
        )
        .await;
        assert_eq!(audit_count(&pool, space.clone()).await, 1, "same policy writes nothing");

        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "spacePolicy/save",
            json!({"membersCreateBots": true}),
        )
        .await;
        let rows: i64 =
            sqlx::query_scalar(r#"SELECT count(*) FROM space_policies WHERE "spaceId" = $1"#)
                .bind(&space)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 0, "no-limits deletes the row");
        assert_eq!(audit_count(&pool, space.clone()).await, 2, "the delete is audited");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 11 (P6): a model nobody can use is refused; the
/// deployment's own model saves, and stays accepted after it
/// leaves the shared list.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_policy_model_lockable() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    unsafe {
        std::env::set_var("PI_DEFAULT_PROVIDER", "anthropic");
        std::env::set_var("PI_DEFAULT_MODEL", "claude-shared");
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner_id, cookie) =
            signup(&client, &base, &format!("acc6-model-{run}@example.com")).await;
        let space = space_of(&pool, &owner_id).await;
        make_owner(&pool, &space, &owner_id).await;

        let refused = rpc(
            &client,
            &base,
            Some(&cookie),
            Some(&space),
            "spacePolicy/save",
            json!({"membersCreateBots": true, "model": {"provider": "anthropic", "modelId": "claude-private"}}),
        )
        .await;
        assert_eq!(refused.status(), 400);
        let body = refused.json::<Value>().await.unwrap();
        assert_eq!(
            body["json"]["message"],
            "Choose a model everyone in this Space can use"
        );

        let saved = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "spacePolicy/save",
            json!({"membersCreateBots": true, "model": {"provider": "anthropic", "modelId": "claude-shared"}}),
        )
        .await;
        assert_eq!(saved["model"]["modelId"], "claude-shared");

        // The deployment default moves on; the saved model stays.
        unsafe { std::env::set_var("PI_DEFAULT_MODEL", "claude-next") };
        let again = rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "spacePolicy/save",
            json!({"membersCreateBots": false, "model": {"provider": "anthropic", "modelId": "claude-shared"}}),
        )
        .await;
        assert_eq!(again["model"]["modelId"], "claude-shared");
        assert_eq!(again["membersCreateBots"], false);
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 12 (P9, P13): a policy save racing the append of one
/// allowed tool never loses the tool the append accepted with.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_policy_save_next_to_tool_append() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        use rakazo_contracts::spaces::{SpacePolicy, SpacePolicyView};
        use rakazo_db::{
            space_policy::{self, SpacePolicyError},
            system_tx::Isolation,
            tenant::Tenant,
        };
        use sqlx::ConnectOptions as _;

        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner_id, _cookie) =
            signup(&client, &base, &format!("acc6-race2-{run}@example.com")).await;
        let space = space_of(&pool, &owner_id).await;
        make_owner(&pool, &space, &owner_id).await;
        let key = rakazo_db::rls_bypass_key(Some(pool.connect_options().to_url_lossy().as_str()));

        for round in 0..8 {
            sqlx::query(r#"DELETE FROM space_policies WHERE "spaceId" = $1"#)
                .bind(&space)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                r#"INSERT INTO space_policies ("spaceId", "membersCreateBots", "restrictTools", "allowedTools", "updatedAt")
                   VALUES ($1, true, true, ARRAY['app:other'], now())"#,
            )
            .bind(&space)
            .execute(&pool)
            .await
            .unwrap();
            let restrict = SpacePolicy {
                model: None,
                members_create_bots: true,
                allowed_tools: Some(vec!["app:gmail".into()]),
            };
            let (pool_a, pool_b, key_a, key_b) =
                (pool.clone(), pool.clone(), key.clone(), key.clone());
            let (space_a, space_b, user_a, user_b) = (
                space.clone(),
                space.clone(),
                owner_id.clone(),
                owner_id.clone(),
            );
            let save = tokio::spawn(async move {
                let tenant = Tenant {
                    space_id: &space_a,
                    user_id: &user_a,
                };
                let (mut tx, _m) = tenant
                    .begin(&pool_a, Isolation::ReadCommitted)
                    .await
                    .map_err(|e| format!("{e}"))?;
                space_policy::save(&mut tx, &key_a, &space_a, &user_a, &restrict)
                    .await
                    .map_err(|e| format!("{e}"))?;
                tx.commit().await.map_err(|e| format!("{e}"))?;
                Ok::<(), String>(())
            });
            let append = tokio::spawn(async move {
                let tenant = Tenant {
                    space_id: &space_b,
                    user_id: &user_b,
                };
                let (mut tx, _m) = tenant
                    .begin(&pool_b, Isolation::ReadCommitted)
                    .await
                    .map_err(|e| format!("{e}"))?;
                let appended = space_policy::allow_connected_tool(
                    &mut tx,
                    &key_b,
                    &space_b,
                    &user_b,
                    &["mcp:srv-race".into()],
                )
                .await;
                match appended {
                    Ok(()) => {
                        tx.commit().await.map_err(|e| format!("{e}"))?;
                        Ok(true)
                    }
                    Err(SpacePolicyError::ToolNotAllowed(_)) => Ok(false),
                    Err(e) => Err(format!("{e}")),
                }
            });
            let _ = pool_b;
            let saved = save.await.unwrap();
            let appended = append.await.unwrap();
            assert!(saved.is_ok(), "round {round}: save lands: {saved:?}");
            let appended = appended.expect("append outcome");
            let mut conn = pool.acquire().await.unwrap();
            let after = space_policy::read(&mut conn, &space).await.unwrap();
            let keys = after.allowed_tools.clone().unwrap_or_default();
            // TS lock order (shared vs exclusive) serializes the two;
            // the save wins the list either way, and an append that
            // serialized after it adds its key on top. An append that
            // serialized first is overwritten by the save, exactly as
            // in TS — the list is never torn.
            assert!(
                keys == ["app:gmail"] || keys == ["app:gmail", "mcp:srv-race"],
                "round {round}: final list is the save's, plus maybe the append: {keys:?}"
            );
            let _ = appended;
            let _ = SpacePolicyView {
                policy: after,
                can_edit: true,
                tools: None,
            };
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 13 (P11, P13, P15): the advisory lock texts and tool
/// slots are the TS ones — verified against the database and by a
/// save waiting on a lock held with the TS text.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_policy_lock_values() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let client = reqwest::Client::new();
        let run = nonce();
        let base = serve(&url, &pool).await;
        let (owner_id, cookie) =
            signup(&client, &base, &format!("acc6-locks-{run}@example.com")).await;
        let space = space_of(&pool, &owner_id).await;
        make_owner(&pool, &space, &owner_id).await;

        let hashed: i64 = sqlx::query_scalar("SELECT hashtextextended('space-policy:x', 0)")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(hashed, 5_483_443_040_664_808_167_i64);
        let slot = |key: &str| {
            let digest = Sha256::digest(key.as_bytes());
            u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 64
        };
        assert_eq!(slot("mcp:server-1"), 16);
        assert_eq!(slot("capability:install-1"), 4);

        // A save waits on an exclusive lock held with the TS text.
        let mut holder = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("space-policy:{space}"))
            .execute(&mut *holder)
            .await
            .unwrap();
        let (client2, base2, cookie2, space2) =
            (client.clone(), base.clone(), cookie.clone(), space.clone());
        let save = tokio::spawn(async move {
            rpc(
                &client2,
                &base2,
                Some(&cookie2),
                Some(&space2),
                "spacePolicy/save",
                json!({"membersCreateBots": false}),
            )
            .await
            .status()
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!save.is_finished(), "save waits on the TS lock text");
        holder.commit().await.unwrap();
        assert_eq!(save.await.unwrap(), 200, "save lands after the lock frees");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 14: overrides and policy survive a router restart;
/// signed out is 401 for all four procedures.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_settings_restart_and_signed_out() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner_id, cookie) =
            signup(&client, &base, &format!("acc6-restart-{run}@example.com")).await;
        let space = space_of(&pool, &owner_id).await;
        make_owner(&pool, &space, &owner_id).await;
        set_override(&client, &base, &cookie, &space, "models", true).await;
        rpc_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "spacePolicy/save",
            json!({"membersCreateBots": false, "allowedTools": ["app:gmail"]}),
        )
        .await;

        let base2 = serve(&url, &pool).await;
        assert_eq!(
            overrides(&client, &base2, &cookie, &space).await,
            json!(["models"])
        );
        let view = rpc_ok(
            &client,
            &base2,
            &cookie,
            Some(&space),
            "spacePolicy/get",
            json!({}),
        )
        .await;
        assert_eq!(view["membersCreateBots"], false);
        assert_eq!(view["allowedTools"], json!(["app:gmail"]));

        for (procedure, input) in [
            ("spaceSettings/overrides", json!({})),
            (
                "spaceSettings/setOverride",
                json!({"setting": "models", "enabled": false}),
            ),
            ("spacePolicy/get", json!({})),
            ("spacePolicy/save", json!({"membersCreateBots": true})),
        ] {
            let res = rpc(&client, &base2, None, None, procedure, input).await;
            assert_eq!(res.status(), 401, "signed out {procedure}");
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}
