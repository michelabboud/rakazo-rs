//! ACC-7 gated PG acceptance: AI data-sharing consent (S1-S11,
//! W1-W4, K1-K4). Sources not connected yet (cloud agents, image
//! connection, page revisions) are asserted absent by design here.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-ai-consent-secret-32charsxx!";
const ENC_KEY: &str = "test-encryption-key-for-consent-tests";
const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
    ("ENCRYPTION_KEY", ENC_KEY),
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
        "ENCRYPTION_KEY",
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

/// (user_id, cookie header)
async fn signup(client: &reqwest::Client, base: &str, email: &str) -> (String, String) {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Consent User"}))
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

/// TS recipient key: SHA-256 of the compact JSON array.
fn key(use_: &str, provider: &str, endpoint: &str) -> String {
    let material = json!([use_, provider, endpoint]).to_string();
    Sha256::digest(material.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn find_recipient<'a>(status: &'a Value, key: &str) -> Option<&'a Value> {
    status["recipients"]
        .as_array()?
        .iter()
        .find(|r| r["key"] == key)
}

/// Seal a credential secret and connect it (bare key plaintext, or
/// the JSON a custom server stores).
async fn seed_credential(
    pool: &PgPool,
    cred_id: &str,
    user_id: &str,
    provider: &str,
    plaintext: &str,
) {
    let secret_id = format!("secret-{cred_id}");
    let ciphertext = rakazo_auth::secret_seal::seal_secret(ENC_KEY, &secret_id, plaintext);
    sqlx::query(
        r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext, "createdAt")
           VALUES ($1, $2, NULL, 'model-credential', $3, now())"#,
    )
    .bind(&secret_id)
    .bind(user_id)
    .bind(ciphertext)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO user_model_credentials (id, "userId", provider, label, "secretId", "updatedAt")
           VALUES ($1, $2, $3, 'Key', $4, now())"#,
    )
    .bind(cred_id)
    .bind(user_id)
    .bind(provider)
    .bind(&secret_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_preference(pool: &PgPool, user_id: &str, cred_id: &str, model_id: &str) {
    sqlx::query(
        r#"INSERT INTO user_model_preferences ("userId", "credentialId", "modelId", "updatedAt")
           VALUES ($1, $2, $3, now())
           ON CONFLICT ("userId", "credentialId") DO UPDATE SET "modelId" = EXCLUDED."modelId""#,
    )
    .bind(user_id)
    .bind(cred_id)
    .bind(model_id)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_bot(
    pool: &PgPool,
    id: &str,
    space: &str,
    user_id: &str,
    provider: Option<&str>,
    model: Option<&str>,
    cred_id: Option<&str>,
    archived: bool,
    with_thread: bool,
) {
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt",
                             "modelProvider", "modelId", "modelCredentialId", "archivedAt")
           VALUES ($1,$2,$3,$4,'blue',now(),$5,$6,$7, CASE WHEN $8 THEN now() END)"#,
    )
    .bind(id)
    .bind(space)
    .bind(user_id)
    .bind(id)
    .bind(provider)
    .bind(model)
    .bind(cred_id)
    .bind(archived)
    .execute(pool)
    .await
    .unwrap();
    if with_thread {
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "createdAt")
               VALUES ($1,$2,$3,$4,now())"#,
        )
        .bind(format!("thread-{id}"))
        .bind(space)
        .bind(id)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    }
}

#[allow(clippy::too_many_arguments)]
async fn seed_routine(
    pool: &PgPool,
    id: &str,
    space: &str,
    bot_id: &str,
    user_id: &str,
    provider: &str,
    model: &str,
    active: bool,
) {
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, active, crons, "updatedAt", "modelProvider", "modelId")
           VALUES ($1,$2,$3,$4,$1,$1,$5,ARRAY[]::text[],now(),$6,$7)"#,
    )
    .bind(id)
    .bind(space)
    .bind(bot_id)
    .bind(user_id)
    .bind(active)
    .bind(provider)
    .bind(model)
    .execute(pool)
    .await
    .unwrap();
}

async fn consent_rows(pool: &PgPool, user_id: &str, space_id: &str) -> (i64, i64) {
    let consents: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM ai_data_consents WHERE "userId" = $1 AND "spaceId" = $2"#,
    )
    .bind(user_id)
    .bind(space_id)
    .fetch_one(pool)
    .await
    .unwrap();
    let declines: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM ai_data_declines WHERE "userId" = $1 AND "spaceId" = $2"#,
    )
    .bind(user_id)
    .bind(space_id)
    .fetch_one(pool)
    .await
    .unwrap();
    (consents, declines)
}

/// Acceptance 1 (W2): consent is per person and per space, and
/// survives a restart (a fresh router over the same database).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_consent_allow_isolated_and_persistent() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie, ) = signup(&client, &base, &format!("consent-own1-{run}@example.com")).await;
        let (member, member_cookie) = signup(&client, &base, &format!("consent-mem1-{run}@example.com")).await;
        let (owner2, cookie2) = signup(&client, &base, &format!("consent-own2-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        let space2 = space_of(&pool, &owner2).await;
        add_member(&pool, &member, &org, &space, "member", &run).await;
        seed_credential(&pool, "cred-a1", &owner, "anthropic", "sk-ant-test").await;
        seed_preference(&pool, &owner, "cred-a1", "claude-x").await;
        seed_bot(&pool, "bot-a1", &space, &owner, Some("anthropic"), Some("claude-x"), Some("cred-a1"), false, true).await;
        let recipient_key = key("model", "anthropic", "");
        let status = rpc_ok(&client, &base, &cookie, &space, "aiConsent/status", json!({})).await;
        let recipient = find_recipient(&status, &recipient_key).expect("anthropic recipient");
        assert_eq!(recipient["allowed"], false);
        assert!(recipient.get("optional").is_none(), "required carries no optional key");
        let allowed = rpc_ok(
            &client, &base, &cookie, &space, "aiConsent/allow",
            json!({"scope": status["scope"], "version": status["version"], "keys": [recipient_key]}),
        ).await;
        assert_eq!(find_recipient(&allowed, &recipient_key).unwrap()["allowed"], true);
        // Another member, and the same key in another space, are untouched.
        let other = rpc_ok(&client, &base, &member_cookie, &space, "aiConsent/status", json!({})).await;
        assert!(
            find_recipient(&other, &recipient_key).is_none(),
            "the member has no anthropic connection of their own to allow"
        );
        seed_credential(&pool, "cred-a2", &owner2, "anthropic", "sk-ant-test").await;
        seed_preference(&pool, &owner2, "cred-a2", "claude-x").await;
        seed_bot(&pool, "bot-a2", &space2, &owner2, Some("anthropic"), Some("claude-x"), Some("cred-a2"), false, true).await;
        let other_space = rpc_ok(&client, &base, &cookie2, &space2, "aiConsent/status", json!({})).await;
        assert_eq!(find_recipient(&other_space, &recipient_key).unwrap()["allowed"], false);
        // Restart: a new router over the same database still sees it.
        let base2 = serve(&url, &pool).await;
        let restarted = rpc_ok(&client, &base2, &cookie, &space, "aiConsent/status", json!({})).await;
        assert_eq!(find_recipient(&restarted, &recipient_key).unwrap()["allowed"], true);
    }).await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 2 (W1): a stale scope, version or unknown key is a
/// 409 conflict with the review text, and writes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_consent_allow_conflicts() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("consent-conf-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        seed_credential(&pool, "cred-c1", &owner, "anthropic", "sk-ant-test").await;
        seed_preference(&pool, &owner, "cred-c1", "claude-x").await;
        seed_bot(&pool, "bot-c1", &space, &owner, Some("anthropic"), Some("claude-x"), Some("cred-c1"), false, true).await;
        let recipient_key = key("model", "anthropic", "");
        let status = rpc_ok(&client, &base, &cookie, &space, "aiConsent/status", json!({})).await;
        let cases = [
            json!({"scope": "stale", "version": status["version"], "keys": [recipient_key]}),
            json!({"scope": status["scope"], "version": "2000-01-01", "keys": [recipient_key]}),
            json!({"scope": status["scope"], "version": status["version"], "keys": ["no-such-key"]}),
        ];
        for input in cases {
            let res = rpc(&client, &base, Some(&cookie), Some(&space), "aiConsent/allow", input).await;
            let status_code = res.status();
            let body = res.json::<Value>().await.unwrap();
            assert_eq!(status_code, 409);
            assert_eq!(body["json"]["message"], "AI data sharing changed. Review it again.");
        }
        assert_eq!(consent_rows(&pool, &owner, &space).await, (0, 0));
    }).await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 3 (W3): declining a required recipient conflicts;
/// declining an optional one sticks until allowed.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_consent_decline_required_and_optional() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("consent-dec-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        seed_credential(&pool, "cred-d1", &owner, "anthropic", "sk-ant-test").await;
        seed_preference(&pool, &owner, "cred-d1", "claude-x").await;
        seed_credential(&pool, "cred-d2", &owner, "deepseek", "sk-ds-test").await;
        seed_preference(&pool, &owner, "cred-d2", "deepseek-x").await;
        seed_bot(&pool, "bot-d1", &space, &owner, Some("deepseek"), Some("deepseek-x"), Some("cred-d2"), false, true).await;
        // Preference only for anthropic: no bot pins it, so it stays optional.
        let recipient_key = key("model", "anthropic", "");
        let status = rpc_ok(&client, &base, &cookie, &space, "aiConsent/status", json!({})).await;
        assert_eq!(find_recipient(&status, &recipient_key).unwrap()["optional"], true);
        // The pinned bot's model is required: declining it conflicts.
        let required_key = key("model", "deepseek", "");
        let res = rpc(
            &client, &base, Some(&cookie), Some(&space), "aiConsent/decline",
            json!({"scope": status["scope"], "version": status["version"], "keys": [required_key]}),
        ).await;
        assert_eq!(res.status(), 409);
        let declined = rpc_ok(
            &client, &base, &cookie, &space, "aiConsent/decline",
            json!({"scope": status["scope"], "version": status["version"], "keys": [recipient_key]}),
        ).await;
        assert_eq!(declined["ok"], true);
        let status = rpc_ok(&client, &base, &cookie, &space, "aiConsent/status", json!({})).await;
        let recipient = find_recipient(&status, &recipient_key).unwrap();
        assert_eq!(recipient["declined"], true);
        assert_eq!(recipient["allowed"], false);
        let allowed = rpc_ok(
            &client, &base, &cookie, &space, "aiConsent/allow",
            json!({"scope": status["scope"], "version": status["version"], "keys": [recipient_key]}),
        ).await;
        let recipient = find_recipient(&allowed, &recipient_key).unwrap();
        assert_eq!(recipient["allowed"], true);
        assert_ne!(recipient["declined"], true, "allow clears the decline");
        assert_eq!(consent_rows(&pool, &owner, &space).await, (1, 0));
    }).await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 4 (S8): a bot that needs a model makes it required;
/// asking about another bot leaves the backup mention optional.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_consent_optional_merging() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("consent-merge-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        seed_credential(&pool, "cred-m1", &owner, "anthropic", "sk-ant-test").await;
        seed_preference(&pool, &owner, "cred-m1", "claude-x").await;
        seed_credential(&pool, "cred-m2", &owner, "openai", "sk-oai-test").await;
        seed_preference(&pool, &owner, "cred-m2", "gpt-x").await;
        seed_bot(&pool, "bot-m-a", &space, &owner, Some("anthropic"), Some("claude-x"), Some("cred-m1"), false, true).await;
        seed_bot(&pool, "bot-m-b", &space, &owner, Some("openai"), Some("gpt-x"), Some("cred-m2"), false, true).await;
        sqlx::query(
            r#"INSERT INTO user_model_role_choices ("userId", role, position, provider, "modelId", "credentialId")
               VALUES ($1, 'main', 1, 'anthropic', 'claude-x', 'cred-m1')"#,
        )
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();
        let recipient_key = key("model", "anthropic", "");
        let targeted = rpc_ok(&client, &base, &cookie, &space, "aiConsent/status", json!({"botId": "bot-m-a"})).await;
        let recipient = find_recipient(&targeted, &recipient_key).expect("anthropic for bot A");
        assert!(recipient.get("optional").is_none(), "required for its bot");
        let other = rpc_ok(&client, &base, &cookie, &space, "aiConsent/status", json!({"botId": "bot-m-b"})).await;
        let recipient = find_recipient(&other, &recipient_key).expect("anthropic backup");
        assert_eq!(recipient["optional"], true);
    }).await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 5 (W4): revoke one key, then all, in one space only.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_consent_revoke() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("consent-rev-{run}@example.com")).await;
        let (owner2, cookie2) = signup(&client, &base, &format!("consent-rev2-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
                let space2 = space_of(&pool, &owner2).await;
        let org2 = org_of(&pool, &space2).await;
        add_member(&pool, &owner, &org2, &space2, "member", &run).await;
        seed_credential(&pool, "cred-r1", &owner, "anthropic", "sk-ant-test").await;
        seed_preference(&pool, &owner, "cred-r1", "claude-x").await;
        seed_bot(&pool, "bot-r1", &space, &owner, Some("anthropic"), Some("claude-x"), Some("cred-r1"), false, true).await;
        seed_bot(&pool, "bot-r2", &space2, &owner, Some("anthropic"), Some("claude-x"), Some("cred-r1"), false, true).await;
        let recipient_key = key("model", "anthropic", "");
        for (cookie_s, space_s) in [(&cookie, &space), (&cookie, &space2)] {
            let status = rpc_ok(&client, &base, cookie_s, space_s, "aiConsent/status", json!({})).await;
            rpc_ok(
                &client, &base, cookie_s, space_s, "aiConsent/allow",
                json!({"scope": status["scope"], "version": status["version"], "keys": [recipient_key]}),
            ).await;
        }
        assert_eq!(consent_rows(&pool, &owner, &space).await, (1, 0));
        assert_eq!(consent_rows(&pool, &owner, &space2).await, (1, 0));
        let revoked = rpc_ok(&client, &base, &cookie, &space, "aiConsent/revoke", json!({"key": recipient_key})).await;
        assert_eq!(find_recipient(&revoked, &recipient_key).unwrap()["allowed"], false);
        assert_eq!(consent_rows(&pool, &owner, &space2).await, (1, 0), "other space untouched");
        rpc_ok(&client, &base, &cookie, &space2, "aiConsent/revoke", json!({"key": null})).await;
        assert_eq!(consent_rows(&pool, &owner, &space2).await, (0, 0), "null revokes all");
        let _ = cookie2;
    }).await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 6 (W5): rows of an older version count as neither.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_consent_stale_version_rows() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("consent-stale-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        seed_credential(&pool, "cred-s1", &owner, "anthropic", "sk-ant-test").await;
        seed_preference(&pool, &owner, "cred-s1", "claude-x").await;
        seed_bot(
            &pool,
            "bot-s1",
            &space,
            &owner,
            Some("anthropic"),
            Some("claude-x"),
            Some("cred-s1"),
            false,
            true,
        )
        .await;
        let recipient_key = key("model", "anthropic", "");
        sqlx::query(
            r#"INSERT INTO ai_data_consents ("userId","spaceId","recipientKey",version,"grantedAt")
               VALUES ($1,$2,$3,'2000-01-01',now())"#,
        )
        .bind(&owner)
        .bind(&space)
        .bind(&recipient_key)
        .execute(&pool)
        .await
        .unwrap();
        let status = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "aiConsent/status",
            json!({}),
        )
        .await;
        assert_eq!(
            find_recipient(&status, &recipient_key).unwrap()["allowed"],
            false
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 7 (K3): a custom server's name shows only its
/// origin; two addresses on it are two recipients.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_consent_custom_server_origin() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("consent-custom-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let first_url = "https://user:pass@Example.COM:8443/v1/chat?token=x#frag";
        let first =
            json!({"kind": "openai_compatible", "baseUrl": first_url, "enabledModelIds": ["m1"]})
                .to_string();
        seed_credential(&pool, "cred-x1", &owner, "openai-compatible", &first).await;
        seed_preference(&pool, &owner, "cred-x1", "m1").await;
        seed_bot(
            &pool,
            "bot-x1",
            &space,
            &owner,
            Some("openai-compatible"),
            Some("m1"),
            Some("cred-x1"),
            false,
            true,
        )
        .await;
        let second_url = "https://example.com:8443/v1/other";
        let second =
            json!({"kind": "openai_compatible", "baseUrl": second_url, "enabledModelIds": ["m2"]})
                .to_string();
        seed_credential(&pool, "cred-x2", &owner, "openai-compatible", &second).await;
        seed_preference(&pool, &owner, "cred-x2", "m2").await;
        let status = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "aiConsent/status",
            json!({}),
        )
        .await;
        let first_key = key("model", "openai-compatible", first_url);
        let recipient = find_recipient(&status, &first_key).expect("first custom server");
        assert_eq!(
            recipient["name"],
            "Custom AI server (https://example.com:8443)"
        );
        for leak in ["user", "pass", "token", "chat", "frag"] {
            assert!(
                !recipient["name"].as_str().unwrap().contains(leak),
                "name leaks {leak}"
            );
        }
        let second_key = key("model", "openai-compatible", second_url);
        assert_ne!(first_key, second_key, "different addresses, different keys");
        assert!(
            find_recipient(&status, &second_key).is_some(),
            "second address listed"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 8 (S7): a paused routine is not counted until named,
/// and another member's routine never appears.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_consent_routine_visibility() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("consent-rtl-{run}@example.com")).await;
        let (member, _member_cookie) =
            signup(&client, &base, &format!("consent-rtm-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        add_member(&pool, &member, &org, &space, "member", &run).await;
        seed_bot(
            &pool, "bot-rt", &space, &owner, None, None, None, false, true,
        )
        .await;
        // A connected credential with no preference: runnable when
        // the routine runs, invisible while it is paused.
        seed_credential(&pool, "cred-rt", &owner, "anthropic", "sk-ant-test").await;
        seed_routine(
            &pool,
            "routine-paused",
            &space,
            "bot-rt",
            &owner,
            "anthropic",
            "claude-x",
            false,
        )
        .await;
        seed_routine(
            &pool,
            "routine-member",
            &space,
            "bot-rt",
            &member,
            "deepseek",
            "deepseek-x",
            true,
        )
        .await;
        let anthropic_key = key("model", "anthropic", "");
        let deepseek_key = key("model", "deepseek", "");
        let status = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "aiConsent/status",
            json!({}),
        )
        .await;
        assert!(
            find_recipient(&status, &anthropic_key).is_none(),
            "paused routine not counted"
        );
        assert!(
            find_recipient(&status, &deepseek_key).is_none(),
            "member routine hidden"
        );
        let named = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "aiConsent/status",
            json!({"routineId": "routine-paused"}),
        )
        .await;
        assert!(
            find_recipient(&named, &anthropic_key).is_some(),
            "named routine counted"
        );
        let member_named = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "aiConsent/status",
            json!({"routineId": "routine-member"}),
        )
        .await;
        assert!(
            find_recipient(&member_named, &deepseek_key).is_none(),
            "still not the caller's routine"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 9 (S4): archived bots contribute nothing; a bot from
/// another space, an archived bot, and a bot without a thread are
/// all the conversation's 404.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_consent_bot_visibility() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("consent-bot-{run}@example.com")).await;
        let (owner2, cookie2) =
            signup(&client, &base, &format!("consent-bot2-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let space2 = space_of(&pool, &owner2).await;
        seed_credential(&pool, "cred-b1", &owner, "anthropic", "sk-ant-test").await;
        seed_bot(
            &pool,
            "bot-arch",
            &space,
            &owner,
            Some("anthropic"),
            Some("claude-x"),
            Some("cred-b1"),
            true,
            true,
        )
        .await;
        seed_bot(
            &pool,
            "bot-nothread",
            &space,
            &owner,
            Some("openai"),
            Some("gpt-x"),
            None,
            false,
            false,
        )
        .await;
        seed_bot(
            &pool,
            "bot-foreign",
            &space2,
            &owner2,
            Some("anthropic"),
            Some("claude-x"),
            None,
            false,
            true,
        )
        .await;
        let status = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "aiConsent/status",
            json!({}),
        )
        .await;
        assert!(
            find_recipient(&status, &key("model", "anthropic", "")).is_none(),
            "archived bot contributes nothing"
        );
        for bot_id in ["bot-arch", "bot-nothread", "bot-foreign", "bot-missing"] {
            let res = rpc(
                &client,
                &base,
                Some(&cookie),
                Some(&space),
                "aiConsent/status",
                json!({"botId": bot_id}),
            )
            .await;
            assert_eq!(res.status(), 404, "bot {bot_id}");
        }
        let _ = cookie2;
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 10 (S2): key lists are 1 to 200; signed out is 401.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_consent_validation() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) =
            signup(&client, &base, &format!("consent-val-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let status = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "aiConsent/status",
            json!({}),
        )
        .await;
        for keys in [json!([]), json!(vec!["k"; 201])] {
            let res = rpc(
                &client,
                &base,
                Some(&cookie),
                Some(&space),
                "aiConsent/allow",
                json!({"scope": status["scope"], "version": status["version"], "keys": keys}),
            )
            .await;
            assert_eq!(res.status(), 400, "key list shape refused");
        }
        let res = rpc(
            &client,
            &base,
            None,
            Some(&space),
            "aiConsent/status",
            json!({}),
        )
        .await;
        assert_eq!(res.status(), 401, "signed out");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 11 (S3): the scripted runtime has no model
/// recipients; voice still lists its default connection.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_consent_scripted_and_voice() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie) = signup(&client, &base, &format!("consent-scr-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        seed_credential(&pool, "cred-v1", &owner, "anthropic", "sk-ant-test").await;
        seed_preference(&pool, &owner, "cred-v1", "claude-x").await;
        seed_bot(&pool, "bot-v1", &space, &owner, Some("anthropic"), Some("claude-x"), Some("cred-v1"), false, true).await;
        // A default voice connection in the account copy.
        let voice_secret = format!("secret-voice-{run}");
        let voice_cipher = rakazo_auth::secret_seal::seal_secret(ENC_KEY, &voice_secret, "voice-key");
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext, "createdAt")
               VALUES ($1,$2,NULL,'voice-credential',$3,now())"#,
        ).bind(&voice_secret).bind(&owner).bind(voice_cipher).execute(&pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO user_voice_credentials (id, "userId", provider, "secretId", "updatedAt")
               VALUES ('voice-cred-1', $1, 'elevenlabs', $2, now())"#,
        ).bind(&owner).bind(&voice_secret).execute(&pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO user_voice_preferences ("userId","credentialId","voiceId","isDefault","updatedAt")
               VALUES ($1,'voice-cred-1','voice-9',true,now())"#,
        ).bind(&owner).execute(&pool).await.unwrap();
        let voice_key = key("voice", "elevenlabs", "");
        let voiced = rpc_ok(&client, &base, &cookie, &space, "aiConsent/status", json!({"uses": ["voice"]})).await;
        let recipient = find_recipient(&voiced, &voice_key).expect("voice recipient");
        assert_eq!(recipient["use"], "voice");
        assert!(recipient.get("optional").is_none());
        let res = rpc(
            &client, &base, Some(&cookie), Some(&space), "aiConsent/decline",
            json!({"scope": voiced["scope"], "version": voiced["version"], "keys": [voice_key]}),
        ).await;
        assert_eq!(res.status(), 409, "the default voice is required");
        // Scripted runtime: no model recipients at all.
        // SAFETY: this test owns the process env (serial suite).
        unsafe { std::env::set_var("AGENT_RUNTIME", "scripted") };
        let scripted = rpc_ok(&client, &base, &cookie, &space, "aiConsent/status", json!({})).await;
        assert!(
            scripted["recipients"].as_array().unwrap().iter().all(|r| r["use"] != "model"),
            "scripted runtime discloses no models"
        );
        // SAFETY: this test owns the process env (serial suite).
        unsafe { std::env::remove_var("AGENT_RUNTIME") };
    }).await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}
