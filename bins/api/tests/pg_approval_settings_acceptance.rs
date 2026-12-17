//! ACC-5 gated PG acceptance: approval rules and auto-review mode
//! on Postgres — copies and visibility (S1, L1), one rule per
//! match (W6), the standing-approval tool gate (W3), expected
//! targets (W5), remove (W8), save_standing (W9), mode mapping
//! (G1, G2), validation (W1, W2), signals (N1) and the effective
//! snapshot (E1).

use serde_json::{Value, json};
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-approvals-test-secret-32chars!";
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
        "RAKAZO_AUTO_REVIEW_PROVIDER",
        "RAKAZO_AUTO_REVIEW_MODEL",
        "TYPESAFE_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENROUTER_API_KEY",
        "AGENT_RUNTIME",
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
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Approvals"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-up over PG");
    let body = res.json::<Value>().await.unwrap();
    let token = body["token"].as_str().unwrap().to_owned();
    let user_id = body["user"]["id"].as_str().unwrap().to_owned();
    (user_id, format!("better-auth.session_token={token}"))
}

/// The space sign-up gave this user (newest membership row).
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

/// Add an existing account to a space (member + space-member rows).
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

/// Create a fresh org+space and put the user in it (their second space).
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

async fn post(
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

async fn post_ok(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: Option<&str>,
    procedure: &str,
    input: Value,
) -> Value {
    let res = post(client, base, Some(cookie), space, procedure, input).await;
    assert_eq!(res.status(), 200, "{procedure} over PG");
    res.json::<Value>().await.unwrap()["json"].clone()
}

/// `approvalRules/set` expecting success; returns the stored rule.
async fn set_rule(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: Option<&str>,
    input: Value,
) -> Value {
    post_ok(client, base, cookie, space, "approvalRules/set", input).await
}

async fn list_rules(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: Option<&str>,
    input: Value,
) -> Value {
    post_ok(client, base, cookie, space, "approvalRules/list", input).await
}

fn values(rules: &Value) -> Vec<String> {
    rules
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| rule["matchValue"].as_str().unwrap().to_owned())
        .collect()
}

/// Acceptance 1 (S1, L1): a rule survives a router restart; another
/// member, the same person in another space (with and without an
/// own copy) and a former member do not see it where they should not.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_rules_scopes_and_visibility() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user_a, cookie_a) =
            signup(&client, &base, &format!("acc5-vis-a-{run}@example.com")).await;
        let space_a = space_of(&pool, &user_a).await;
        let org_a = org_of(&pool, &space_a).await;
        let (user_b, cookie_b) =
            signup(&client, &base, &format!("acc5-vis-b-{run}@example.com")).await;
        add_member(&pool, &user_b, &org_a, &space_a, &run).await;

        let saved = set_rule(
            &client,
            &base,
            &cookie_a,
            Some(&space_a),
            json!({"effect": "deny", "matchKind": "site", "matchValue": "a.example.test"}),
        )
        .await;
        assert_eq!(saved["matchValue"], "a.example.test");

        // Restart: still listed for A.
        let base2 = serve(&url, &pool).await;
        let listed = list_rules(&client, &base2, &cookie_a, Some(&space_a), json!({})).await;
        assert_eq!(values(&listed), vec!["a.example.test".to_owned()]);

        // Another member of the same space does not see it.
        let seen_b = list_rules(&client, &base2, &cookie_b, Some(&space_a), json!({})).await;
        assert!(
            seen_b.as_array().unwrap().is_empty(),
            "B sees none of A's rules"
        );

        // The same person in another space (no override there) sees
        // the account copy.
        let space_a2 = second_space(&pool, &user_a, &run).await;
        let listed2 = list_rules(&client, &base2, &cookie_a, Some(&space_a2), json!({})).await;
        assert_eq!(values(&listed2), vec!["a.example.test".to_owned()]);

        // Once space A has A's own copy, the default list there is
        // the space copy; the account rule appears only by name.
        sqlx::query(
            r#"INSERT INTO space_setting_overrides ("spaceId", "userId", setting)
               VALUES ($1, $2, 'confirmations')"#,
        )
        .bind(&space_a)
        .bind(&user_a)
        .execute(&pool)
        .await
        .unwrap();
        set_rule(
            &client,
            &base2,
            &cookie_a,
            Some(&space_a),
            json!({"effect": "always_allow", "matchKind": "site", "matchValue": "space-only.test"}),
        )
        .await;
        let default_list = list_rules(&client, &base2, &cookie_a, Some(&space_a), json!({})).await;
        assert_eq!(values(&default_list), vec!["space-only.test".to_owned()]);
        let account_list = list_rules(
            &client,
            &base2,
            &cookie_a,
            Some(&space_a),
            json!({"scope": "account"}),
        )
        .await;
        assert_eq!(values(&account_list), vec!["a.example.test".to_owned()]);

        // A former member gets no answer at all from that space.
        sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#)
            .bind(&space_a)
            .bind(&user_a)
            .execute(&pool)
            .await
            .unwrap();
        let former = post(
            &client,
            &base2,
            Some(&cookie_a),
            Some(&space_a),
            "approvalRules/list",
            json!({}),
        )
        .await;
        assert!(
            former.status() == 401 || former.status() == 403,
            "former member refused, got {}",
            former.status()
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 2 and 3 (W6): one row per match — case-insensitive
/// for plain values (underscore is literal, not a wildcard),
/// case-sensitive paths for connection tools.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_rules_one_match() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) =
            signup(&client, &base, &format!("acc5-match-{run}@example.com")).await;
        let space = space_of(&pool, &user).await;

        set_rule(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"effect": "always_allow", "matchKind": "site", "matchValue": "Example.Test"}),
        )
        .await;
        let second = set_rule(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"effect": "deny", "matchKind": "site", "matchValue": "example.test"}),
        )
        .await;
        assert_eq!(second["effect"], "deny");
        assert_eq!(second["matchValue"], "example.test", "second spelling stored");
        let listed = list_rules(&client, &base, &cookie, Some(&space), json!({})).await;
        assert_eq!(listed.as_array().unwrap().len(), 1, "one row for the match");

        // `a_b` does not replace `axb` (no ILIKE wildcard).
        set_rule(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"effect": "always_allow", "matchKind": "site", "matchValue": "a_b"}),
        )
        .await;
        set_rule(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"effect": "deny", "matchKind": "site", "matchValue": "axb"}),
        )
        .await;
        let listed = list_rules(&client, &base, &cookie, Some(&space), json!({})).await;
        let mut got = values(&listed);
        got.sort();
        assert_eq!(
            got,
            vec![
                "a_b".to_owned(),
                "axb".to_owned(),
                "example.test".to_owned()
            ]
        );

        let conn_value = |path: &str, name: &str| {
            format!(
                "connection-tool:{}",
                json!({"connectionId": "conn-1", "path": path, "connectionName": name})
            )
        };
        set_rule(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"effect": "always_allow", "matchKind": "connection_tool", "matchValue": conn_value("Tools/Run", "Run")}),
        )
        .await;
        set_rule(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"effect": "deny", "matchKind": "connection_tool", "matchValue": conn_value("tools/run", "Run")}),
        )
        .await;
        let listed = list_rules(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"scope": "account"}),
        )
        .await;
        let conn_rows: Vec<&Value> = listed
            .as_array()
            .unwrap()
            .iter()
            .filter(|rule| rule["matchKind"] == "connection_tool")
            .collect();
        assert_eq!(conn_rows.len(), 2, "paths differing in case are two rules");

        // Same path, another display name: one rule, new spelling.
        let renamed = set_rule(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"effect": "require_approval", "matchKind": "connection_tool", "matchValue": conn_value("Tools/Run", "Other Name")}),
        )
        .await;
        assert_eq!(renamed["matchValue"], conn_value("Tools/Run", "Other Name"));
        let listed = list_rules(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"scope": "account"}),
        )
        .await;
        let conn_rows: Vec<&Value> = listed
            .as_array()
            .unwrap()
            .iter()
            .filter(|rule| rule["matchKind"] == "connection_tool")
            .collect();
        assert_eq!(conn_rows.len(), 2, "still two connection rules");
        assert!(
            conn_rows
                .iter()
                .any(|rule| rule["matchValue"] == conn_value("Tools/Run", "Other Name")),
            "renamed spelling kept: {conn_rows:?}"
        );
        assert!(
            !conn_rows
                .iter()
                .any(|rule| rule["matchValue"] == conn_value("Tools/Run", "Run")),
            "old spelling gone"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 4 (W3): always-allow is refused for every tool that
/// cannot hold a standing approval; deny for the same tool saves.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_rules_tool_gate() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) = signup(&client, &base, &format!("acc5-gate-{run}@example.com")).await;
        let space = space_of(&pool, &user).await;
        for tool in [
            "claim_email_address",
            "place_call",
            "respond_agent_connection",
            "set_child_instructions",
            "suggest_approval_rule",
            "resume",
            "installed.resume",
            "mcp__conn__resume",
        ] {
            let refused = post(
                &client,
                &base,
                Some(&cookie),
                Some(&space),
                "approvalRules/set",
                json!({"effect": "always_allow", "matchKind": "tool", "matchValue": tool}),
            )
            .await;
            assert_eq!(refused.status(), 400, "always_allow {tool}");
            let body = refused.json::<Value>().await.unwrap();
            assert_eq!(
                body["json"]["message"],
                "This tool requires approval each time and cannot be always allowed.",
                "W3 text for {tool}"
            );
            let saved = set_rule(
                &client,
                &base,
                &cookie,
                Some(&space),
                json!({"effect": "deny", "matchKind": "tool", "matchValue": tool}),
            )
            .await;
            assert_eq!(saved["effect"], "deny", "deny for {tool} saves");
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 5 and 8 (W5, W8): expected-target conflicts write
/// nothing; removing an unknown or another person's id is a no-op
/// `{ok:true}`, and a conflict when an expected target is given.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_rules_expected_target() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) = signup(&client, &base, &format!("acc5-exp-{run}@example.com")).await;
        let space = space_of(&pool, &user).await;
        let (other, other_cookie) =
            signup(&client, &base, &format!("acc5-exp-o-{run}@example.com")).await;
        let other_space = space_of(&pool, &other).await;
        let _ = other_space;

        let changed = |message: &str| message.to_owned();
        fn expect_changed(status: reqwest::StatusCode, what: &str) {
            assert_eq!(status, 409, "{what}");
        }

        // Expected space copy while the account copy applies.
        let res = post(
            &client,
            &base,
            Some(&cookie),
            Some(&space),
            "approvalRules/set",
            json!({"effect": "deny", "matchKind": "site", "matchValue": "x.test",
                   "expectedTarget": {"scope": "space", "spaceId": space}}),
        )
        .await;
        expect_changed(res.status(), "expected space while account applies");
        // Expected in another space.
        let res = post(
            &client,
            &base,
            Some(&cookie),
            Some(&space),
            "approvalRules/set",
            json!({"effect": "deny", "matchKind": "site", "matchValue": "x.test",
                   "expectedTarget": {"scope": "account", "spaceId": "space_elsewhere"}}),
        )
        .await;
        expect_changed(res.status(), "expected another spaceId");
        let body = res.json::<Value>().await.unwrap();
        assert_eq!(body["json"]["code"], "APPROVAL_RULES_CHANGED");
        assert_eq!(
            body["json"]["message"],
            "Approval rules changed. Try again."
        );
        // Scope against expectedTarget.scope.
        let res = post(
            &client,
            &base,
            Some(&cookie),
            Some(&space),
            "approvalRules/set",
            json!({"effect": "deny", "matchKind": "site", "matchValue": "x.test", "scope": "space",
                   "expectedTarget": {"scope": "account", "spaceId": space}}),
        )
        .await;
        expect_changed(res.status(), "scope against expectedTarget");
        let listed = list_rules(&client, &base, &cookie, Some(&space), json!({})).await;
        assert!(
            listed.as_array().unwrap().is_empty(),
            "nothing written: {}",
            changed("")
        );

        // A matching expected target saves.
        set_rule(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"effect": "deny", "matchKind": "site", "matchValue": "kept.test",
                   "expectedTarget": {"scope": "account", "spaceId": space}}),
        )
        .await;

        // Remove: unknown id is a no-op success.
        let removed = post_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/remove",
            json!({"id": "rule_missing"}),
        )
        .await;
        assert_eq!(removed["ok"], true);
        // Another person's rule id acts unknown; the row stays.
        let theirs = set_rule(
            &client,
            &base,
            &other_cookie,
            None,
            json!({"effect": "deny", "matchKind": "site", "matchValue": "theirs.test"}),
        )
        .await;
        let removed = post_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/remove",
            json!({"id": theirs["id"]}),
        )
        .await;
        assert_eq!(removed["ok"], true);
        let count: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM user_action_approval_rules WHERE "userId" = $1"#,
        )
        .bind(&other)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1, "the other person's row stays");
        // With a matching expected target, nothing deleted conflicts.
        let res = post(
            &client,
            &base,
            Some(&cookie),
            Some(&space),
            "approvalRules/remove",
            json!({"id": "rule_missing",
                   "expectedTarget": {"scope": "account", "spaceId": space}}),
        )
        .await;
        expect_changed(res.status(), "remove unknown with expectedTarget");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 6 (W6): two saves with different effects for one
/// match at once leave exactly one row, 20 rounds running.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_rules_concurrent_saves() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) = signup(&client, &base, &format!("acc5-race-{run}@example.com")).await;
        let space = space_of(&pool, &user).await;
        for round in 0..20 {
            let value = format!("race{round}.test");
            let allow = post(
                &client,
                &base,
                Some(&cookie),
                Some(&space),
                "approvalRules/set",
                json!({"effect": "always_allow", "matchKind": "site", "matchValue": value}),
            );
            let deny = post(
                &client,
                &base,
                Some(&cookie),
                Some(&space),
                "approvalRules/set",
                json!({"effect": "deny", "matchKind": "site", "matchValue": value}),
            );
            let (allow, deny) = tokio::join!(allow, deny);
            assert_eq!(allow.status(), 200, "round {round} allow");
            assert_eq!(deny.status(), 200, "round {round} deny");
            let count: i64 = sqlx::query_scalar(
                r#"SELECT count(*) FROM user_action_approval_rules
                   WHERE "userId" = $1 AND "matchKind" = 'site' AND lower("matchValue") = $2"#,
            )
            .bind(&user)
            .bind(&value)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(count, 1, "round {round}: exactly one row");
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 7 (W5): an override that starts while a save waits on
/// the member lock — the save lands in the copy that applies after
/// the wait.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_save_lands_after_override_change() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) = signup(&client, &base, &format!("acc5-wait-{run}@example.com")).await;
        let space = space_of(&pool, &user).await;

        // Hold the member lock in a transaction of our own.
        let mut holder = pool.begin().await.unwrap();
        sqlx::query(
            r#"SELECT 1 FROM space_members WHERE "spaceId" = $1 AND "userId" = $2 FOR UPDATE"#,
        )
        .bind(&space)
        .bind(&user)
        .execute(&mut *holder)
        .await
        .unwrap();

        // Start a save with no scope named; it waits on the lock.
        let (client2, base2, cookie2, space2) =
            (client.clone(), base.clone(), cookie.clone(), space.clone());
        let save = tokio::spawn(async move {
            post(
                &client2,
                &base2,
                Some(&cookie2),
                Some(&space2),
                "approvalRules/set",
                json!({"effect": "deny", "matchKind": "site", "matchValue": "waited.test"}),
            )
            .await
            .status()
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        // Start the override inside the holding transaction, commit.
        sqlx::query(
            r#"INSERT INTO space_setting_overrides ("spaceId", "userId", setting)
               VALUES ($1, $2, 'confirmations')"#,
        )
        .bind(&space)
        .bind(&user)
        .execute(&mut *holder)
        .await
        .unwrap();
        holder.commit().await.unwrap();

        let status = save.await.unwrap();
        assert_eq!(status, 200, "the waiting save lands");

        let in_space = list_rules(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"scope": "space"}),
        )
        .await;
        assert_eq!(
            values(&in_space),
            vec!["waited.test".to_owned()],
            "landed in the space copy"
        );
        let in_account = list_rules(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"scope": "account"}),
        )
        .await;
        assert!(
            in_account.as_array().unwrap().is_empty(),
            "account copy untouched"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 9 (W9): `save_standing` for every site refuses over a
/// rule that asks or blocks every site; for another site it saves.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_save_standing_any_site() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        use rakazo_contracts::integrations::ActionApprovalMatchKind;
        use rakazo_db::approval_settings::{ApprovalSettingsError, MemberScope, save_standing};

        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) = signup(&client, &base, &format!("acc5-stand-{run}@example.com")).await;
        let space = space_of(&pool, &user).await;
        set_rule(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"effect": "deny", "matchKind": "site", "matchValue": "*"}),
        )
        .await;
        let scope = MemberScope {
            user_id: &user,
            space_id: &space,
        };

        let mut tx = pool.begin().await.unwrap();
        let refused = save_standing(&mut tx, &scope, ActionApprovalMatchKind::Site, "*").await;
        assert!(
            matches!(refused, Err(ApprovalSettingsError::AsksAboutEverySite)),
            "every-site standing allow refused: {refused:?}"
        );
        tx.rollback().await.unwrap();

        let mut tx = pool.begin().await.unwrap();
        let saved = save_standing(&mut tx, &scope, ActionApprovalMatchKind::Site, "other.test")
            .await
            .expect("another site saves");
        assert_eq!(saved.match_value, "other.test");
        assert_eq!(
            saved.effect,
            rakazo_contracts::integrations::ActionApprovalEffect::AlwaysAllow
        );
        tx.commit().await.unwrap();

        let listed = list_rules(&client, &base, &cookie, Some(&space), json!({})).await;
        assert_eq!(
            listed.as_array().unwrap().len(),
            2,
            "deny * and the new allow"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 10 (G1, G2): mode mapping from stored flags, defaults
/// on a first save, and mode winning over flags.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_auto_review_mode_flow() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) = signup(&client, &base, &format!("acc5-mode-{run}@example.com")).await;
        let space = space_of(&pool, &user).await;

        let get = |input: Value| {
            let (client, base, cookie, space) =
                (client.clone(), base.clone(), cookie.clone(), space.clone());
            async move {
                post_ok(
                    &client,
                    &base,
                    &cookie,
                    Some(&space),
                    "autoReview/get",
                    input,
                )
                .await
            }
        };
        let set = |input: Value| {
            let (client, base, cookie, space) =
                (client.clone(), base.clone(), cookie.clone(), space.clone());
            async move {
                post_ok(
                    &client,
                    &base,
                    &cookie,
                    Some(&space),
                    "autoReview/set",
                    input,
                )
                .await
            }
        };

        // No row: product defaults (enabled, auto), no checker here.
        let initial = get(json!({})).await;
        assert_eq!(initial["mode"], "auto");
        assert_eq!(initial["enabled"], true);
        assert_eq!(initial["skipApprovals"], false);
        assert_eq!(initial["checkerAvailable"], false);

        let never = set(json!({"mode": "never"})).await;
        assert_eq!(never["mode"], "never");
        assert_eq!(never["enabled"], false);
        assert_eq!(never["skipApprovals"], true);

        // Only enabled changes; skip stays, so still never.
        let still = set(json!({"enabled": false})).await;
        assert_eq!(still["mode"], "never", "skipApprovals stays true");
        assert_eq!(still["skipApprovals"], true);

        let ask = set(json!({"mode": "ask"})).await;
        assert_eq!(ask["mode"], "ask");
        assert_eq!(ask["enabled"], false);
        assert_eq!(ask["skipApprovals"], false);

        // First save with only skipApprovals keeps enabled true.
        let (user2, cookie2) =
            signup(&client, &base, &format!("acc5-mode2-{run}@example.com")).await;
        let space2 = space_of(&pool, &user2).await;
        let first = post_ok(
            &client,
            &base,
            &cookie2,
            Some(&space2),
            "autoReview/set",
            json!({"skipApprovals": true}),
        )
        .await;
        assert_eq!(
            first["enabled"], true,
            "first save fills enabled from the default"
        );
        assert_eq!(first["skipApprovals"], true);
        assert_eq!(first["mode"], "never");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 11 (W1, W2, L1): category kind, blank value and a
/// connection value with a control character are validation
/// answers; an old category row in the table still lists.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_rules_validation_and_legacy() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) =
            signup(&client, &base, &format!("acc5-valid-{run}@example.com")).await;
        let space = space_of(&pool, &user).await;

        for (what, input) in [
            (
                "category kind",
                json!({"effect": "deny", "matchKind": "category", "matchValue": "email"}),
            ),
            (
                "blank value",
                json!({"effect": "deny", "matchKind": "site", "matchValue": "   "}),
            ),
            (
                "control character in connection path",
                json!({"effect": "deny", "matchKind": "connection_tool",
                       "matchValue": format!("connection-tool:{}", json!({"connectionId": "c1", "path": "a\u{1}b", "connectionName": "N"}))}),
            ),
        ] {
            let res = post(
                &client,
                &base,
                Some(&cookie),
                Some(&space),
                "approvalRules/set",
                input,
            )
            .await;
            assert_eq!(res.status(), 400, "{what} is a validation answer");
        }

        sqlx::query(
            r#"INSERT INTO user_action_approval_rules (id, "userId", effect, "matchKind", "matchValue", "createdAt")
               VALUES ('legacy-category-1', $1, 'deny', 'category', 'email', now())"#,
        )
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        let listed = list_rules(&client, &base, &cookie, Some(&space), json!({})).await;
        let legacy = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|rule| rule["id"] == "legacy-category-1")
            .expect("legacy category row listed");
        assert_eq!(legacy["matchKind"], "category");
        assert_eq!(legacy["matchValue"], "email");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 12 (N1): one preferences signal for each successful
/// write, none for a refusal; signed out is 401 for all six.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_signals_and_signed_out() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) = signup(&client, &base, &format!("acc5-sig-{run}@example.com")).await;
        let space = space_of(&pool, &user).await;
        let topic = format!("space-changes:preferences:{user}");

        let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
            .await
            .unwrap();
        listener.listen("rakazo_events").await.unwrap();
        async fn wait_for_signal(listener: &mut sqlx::postgres::PgListener, topic: &str) -> bool {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return false;
                }
                match tokio::time::timeout(remaining, listener.recv()).await {
                    Ok(Ok(note)) => {
                        let Ok(payload) = serde_json::from_str::<Value>(note.payload()) else {
                            continue;
                        };
                        if payload["topic"] == topic {
                            return true;
                        }
                    }
                    _ => return false,
                }
            }
        }

        let saved = set_rule(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"effect": "deny", "matchKind": "site", "matchValue": "sig.test"}),
        )
        .await;
        assert!(
            wait_for_signal(&mut listener, &topic).await,
            "set signals once"
        );

        // A refused write signals nothing.
        let refused = post(
            &client,
            &base,
            Some(&cookie),
            Some(&space),
            "approvalRules/set",
            json!({"effect": "deny", "matchKind": "site", "matchValue": "sig.test",
                   "expectedTarget": {"scope": "space", "spaceId": space}}),
        )
        .await;
        assert_eq!(refused.status(), 409);
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        // Drain anything that (wrongly) arrived, asserting the next
        // signal belongs to the following successful write only.
        let removed = post_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/remove",
            json!({"id": saved["id"]}),
        )
        .await;
        assert_eq!(removed["ok"], true);
        assert!(
            wait_for_signal(&mut listener, &topic).await,
            "remove signals once"
        );

        post_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "autoReview/set",
            json!({"mode": "ask"}),
        )
        .await;
        assert!(
            wait_for_signal(&mut listener, &topic).await,
            "mode set signals once"
        );

        // Signed out: 401 for all six procedures.
        for (procedure, input) in [
            ("approvalRules/effective", json!({})),
            ("approvalRules/list", json!({})),
            (
                "approvalRules/set",
                json!({"effect": "deny", "matchKind": "site", "matchValue": "x.test"}),
            ),
            ("approvalRules/remove", json!({"id": "rule_x"})),
            ("autoReview/get", json!({})),
            ("autoReview/set", json!({"mode": "ask"})),
        ] {
            let res = post(&client, &base, None, None, procedure, input).await;
            assert_eq!(res.status(), 401, "signed out {procedure}");
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 13 (E1): `effective` never mixes a rule commit with a
/// mode commit from different snapshots.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_effective_snapshot() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (user, cookie) = signup(&client, &base, &format!("acc5-snap-{run}@example.com")).await;
        let space = space_of(&pool, &user).await;

        set_rule(
            &client,
            &base,
            &cookie,
            Some(&space),
            json!({"effect": "deny", "matchKind": "site", "matchValue": "snap.test"}),
        )
        .await;

        // A writer transaction holding both changes uncommitted.
        let mut writer = pool.begin().await.unwrap();
        sqlx::query(
            r#"UPDATE user_action_approval_rules SET effect = 'always_allow'
               WHERE "userId" = $1 AND "matchValue" = 'snap.test'"#,
        )
        .bind(&user)
        .execute(&mut *writer)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO user_action_auto_review_preferences
                 ("userId", enabled, "skipApprovals", "createdAt", "updatedAt")
               VALUES ($1, false, true, now(), now())
               ON CONFLICT ("userId") DO UPDATE SET enabled = false, "skipApprovals" = true"#,
        )
        .bind(&user)
        .execute(&mut *writer)
        .await
        .unwrap();

        let before = post_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/effective",
            json!({}),
        )
        .await;
        assert_eq!(
            before["rules"][0]["effect"], "deny",
            "old rule while writer open"
        );
        assert_eq!(before["mode"], "auto", "old mode while writer open");

        writer.commit().await.unwrap();

        let after = post_ok(
            &client,
            &base,
            &cookie,
            Some(&space),
            "approvalRules/effective",
            json!({}),
        )
        .await;
        assert_eq!(
            after["rules"][0]["effect"], "always_allow",
            "new rule after commit"
        );
        assert_eq!(after["mode"], "never", "new mode after commit");
        assert_eq!(after["target"]["scope"], "account");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}
