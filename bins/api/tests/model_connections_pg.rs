//! MOD-4 gated PG acceptance: saved model connections over
//! Postgres — credentials listing with main/preference marking,
//! rename, saveModelSettings (merge plus guards), the connect
//! saved path (main role choice, preference, secret rotation,
//! preferences publish), connect validation order, and disconnect
//! one/all with secret cleanup. The router is mounted with a
//! static-map guard; each test runs in its own template database.

#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::{ConnectOptions, PgPool};
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::models_pg::ModelsPgState;
use rakazo_api::rpc_models_pg::router_with_guard;
use rakazo_contracts::ids::{Actor, ThinkingLevel};
use rakazo_contracts::model_secret::{serialize_model_secret, StoredModelSecret};
use rakazo_contracts::models::ModelContextLimits;
use rakazo_db::model_connections::rows::{insert_credential, insert_secret};
use rakazo_db::model_connections::{
    replace_role_primary, save_preference, NewCredential, RoleChoiceRow, RoleTarget,
};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const ENCRYPTION_KEY: &str = "test-encryption-key-for-mod4-pg-tests";
const TOKEN: &str = "mod4-token";

fn set_env() {
    // SAFETY: gated tests own the process env and run one at a time.
    unsafe {
        std::env::set_var("ENCRYPTION_KEY", ENCRYPTION_KEY);
        std::env::set_var("BETTER_AUTH_SECRET", "mod4-pg-test-secret-0123456789");
    }
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

struct Fixture {
    user: String,
    space: String,
    cred_seq: u64,
}

impl Fixture {
    fn next_id(&mut self, prefix: &str) -> String {
        self.cred_seq += 1;
        format!("{prefix}-mod4-{}-{}", nonce(), self.cred_seq)
    }
}

fn mount(pool: &PgPool, fixture: &Fixture) -> axum::Router {
    set_env();
    let actor = Actor {
        user_id: rakazo_contracts::ids::Id::new(fixture.user.clone()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(fixture.space.clone()).unwrap(),
        email: format!("{}@example.test", fixture.user),
        is_deployment_owner: false,
    };
    let ctx = ActorContext {
        actor,
        session_id: Some("session_1".into()),
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    };
    let mut tokens = HashMap::new();
    tokens.insert(TOKEN.to_owned(), ctx);
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    router_with_guard(ModelsPgState::new(pool.clone()), guard)
}

async fn post(
    app: &axum::Router,
    space: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .header("x-rakazo-space-id", space)
                .header("authorization", format!("Bearer {TOKEN}"))
                .body(Body::from(json!({ "json": body }).to_string()))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (status, serde_json::from_slice(&bytes).expect("body is JSON"))
}

async fn seed_user(pool: &PgPool, user: &str) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, 'User', $2, true, 'UTC', now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn fixture(pool: &PgPool, tag: &str) -> Fixture {
    let run = nonce();
    let user = format!("user-{tag}-{run}");
    let space = format!("space-{tag}-{run}");
    seed_user(pool, &user).await;
    Fixture {
        user,
        space,
        cred_seq: 0,
    }
}

/// Insert one connection whose secret is a bare api key, sealed the
/// way the connect path seals it.
async fn seed_credential(
    pool: &PgPool,
    fx: &mut Fixture,
    provider: &str,
    label: &str,
    api_key: &str,
) -> (String, String) {
    let cred_id = fx.next_id("mconn");
    let secret_id = fx.next_id("mcsecret");
    let plaintext = serialize_model_secret(&StoredModelSecret::ApiKey {
        key: api_key.to_owned(),
        zero_data_retention: false,
        max_tokens: None,
        account_id: None,
        gateway_id: None,
        project_id: None,
        region: None,
        limits: ModelContextLimits {
            cache_capabilities: None,
            context_window: None,
        },
        models: None,
    });
    let sealed = rakazo_auth::secret_seal::seal_secret(ENCRYPTION_KEY, &secret_id, &plaintext);
    let mut tx = pool.begin().await.unwrap();
    insert_secret(&mut tx, &secret_id, &fx.user, &sealed).await.unwrap();
    insert_credential(
        &mut tx,
        &NewCredential {
            id: cred_id.clone(),
            user_id: fx.user.clone(),
            provider: provider.to_owned(),
            label: label.to_owned(),
            secret_id: secret_id.clone(),
            supports_images: false,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (cred_id, secret_id)
}

/// Insert a connection row pointing at an existing secret row.
async fn seed_credential_on_secret(
    pool: &PgPool,
    fx: &mut Fixture,
    provider: &str,
    label: &str,
    secret_id: &str,
) -> String {
    let cred_id = fx.next_id("mconn");
    let mut tx = pool.begin().await.unwrap();
    insert_credential(
        &mut tx,
        &NewCredential {
            id: cred_id.clone(),
            user_id: fx.user.clone(),
            provider: provider.to_owned(),
            label: label.to_owned(),
            secret_id: secret_id.to_owned(),
            supports_images: false,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    cred_id
}

async fn seed_main(
    pool: &PgPool,
    fx: &Fixture,
    provider: &str,
    model_id: &str,
    credential_id: Option<String>,
    thinking: Option<ThinkingLevel>,
) {
    let mut tx = pool.begin().await.unwrap();
    replace_role_primary(
        &mut tx,
        &RoleTarget::Account,
        &fx.user,
        "main",
        RoleChoiceRow {
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
            thinking_level: thinking,
            credential_id,
            credit_offering_id: None,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn seed_preference(
    pool: &PgPool,
    fx: &Fixture,
    credential_id: &str,
    model_id: Option<&str>,
    thinking: Option<&str>,
) {
    let mut tx = pool.begin().await.unwrap();
    save_preference(&mut tx, &fx.user, credential_id, model_id, thinking)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn count(pool: &PgPool, sql: &'static str, binds: &[&str]) -> i64 {
    let mut query = sqlx::query_scalar::<_, i64>(sql);
    for bind in binds {
        query = query.bind(*bind);
    }
    query.fetch_one(pool).await.expect("count query")
}

fn dto<'a>(list: &'a [Value], id: &str) -> &'a Value {
    list.iter()
        .find(|row| row["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("credential {id} in list {list:?}"))
}

#[tokio::test]
async fn credentials_listing_marks_main_and_preference() {
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture(&pool, "list").await;
        let app = mount(&pool, &fx);
        let (status, body) = post(&app, &fx.space, "/rpc/models/credentials", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"], json!([]));

        let (cred1, _) = seed_credential(&pool, &mut fx, "openai", "First", "sk-first-key-1234").await;
        let (cred2, _) = seed_credential(&pool, &mut fx, "openai", "Second", "sk-second-key-99").await;
        seed_preference(&pool, &fx, &cred2, Some("gpt-5.5"), Some("medium")).await;
        seed_main(
            &pool,
            &fx,
            "openai",
            "gpt-5.5",
            Some(cred1.clone()),
            Some(ThinkingLevel::High),
        )
        .await;

        let (status, body) = post(&app, &fx.space, "/rpc/models/credentials", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();
        assert_eq!(list.len(), 2);

        let first = dto(&list, &cred1);
        assert_eq!(first["label"], "First");
        assert_eq!(first["provider"], "openai");
        assert_eq!(first["isDefault"], true);
        assert_eq!(first["modelId"], "gpt-5.5");
        assert_eq!(first["thinkingLevel"], "high");
        assert_eq!(first["hasKey"], true);
        assert_eq!(first["authKind"], "api_key");

        let second = dto(&list, &cred2);
        assert_eq!(second["label"], "Second");
        assert_eq!(second["isDefault"], false);
        assert_eq!(second["modelId"], "gpt-5.5");
        assert_eq!(second["thinkingLevel"], "medium");
        assert_eq!(second["preferenceRank"], 0);
    })
    .await;
}

#[tokio::test]
async fn rename_trims_and_guards() {
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture(&pool, "rename").await;
        let app = mount(&pool, &fx);
        let (cred, _) = seed_credential(&pool, &mut fx, "openai", "Old", "sk-rename-key-12").await;

        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/rename",
            json!({ "credentialId": cred, "label": "  Renamed  " }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        let label: String = sqlx::query_scalar("SELECT label FROM user_model_credentials WHERE id = $1")
            .bind(&cred)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(label, "Renamed");

        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/rename",
            json!({ "credentialId": cred, "label": "   " }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body["message"]
                .as_str()
                .unwrap_or_default()
                .contains("label must be 1..=80 characters"),
            "{body}"
        );

        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/rename",
            json!({ "credentialId": "missing-cred", "label": "X" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "Connection not found");
    })
    .await;
}

#[tokio::test]
async fn save_model_settings_merges_and_guards() {
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture(&pool, "settings").await;
        let app = mount(&pool, &fx);
        let (cred, _) = seed_credential(&pool, &mut fx, "openai", "Main", "sk-settings-key1").await;

        let save = |model_id: &'static str, settings: Value| {
            json!({ "credentialId": cred, "modelId": model_id, "settings": settings })
        };
        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/saveModelSettings",
            save("gpt-5.5", json!({ "maxTokens": 4096 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);

        let (status, body) = post(&app, &fx.space, "/rpc/models/credentials", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();
        assert_eq!(dto(&list, &cred)["modelSettings"]["gpt-5.5"]["maxTokens"], 4096);

        // A second save merges into the same entry.
        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/saveModelSettings",
            save("gpt-5.5", json!({ "maxTokens": 8192, "contextWindow": 200000 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = post(&app, &fx.space, "/rpc/models/credentials", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();
        let entry = &dto(&list, &cred)["modelSettings"]["gpt-5.5"];
        assert_eq!(entry["maxTokens"], 8192);
        assert_eq!(entry["contextWindow"], 200000);

        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/saveModelSettings",
            save("  ", json!({ "maxTokens": 1 })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "models.saveModelSettings: choose a model");

        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/saveModelSettings",
            json!({ "credentialId": "missing-cred", "modelId": "gpt-5.5", "settings": { "maxTokens": 1 } }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "Connection not found");

        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/saveModelSettings",
            save("gpt-5.5", json!({ "contextWindow": 1000, "maxTokens": 2000 })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "Maximum output tokens must be below the context limit."
        );
    })
    .await;
}

#[tokio::test]
async fn connect_saved_path_applies_main_preference_and_publishes() {
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture(&pool, "connect").await;
        let app = mount(&pool, &fx);
        let (cred, secret) =
            seed_credential(&pool, &mut fx, "openai", "Seed", "sk-seed-key-1234").await;

        // Listen for the preferences publish before connecting.
        let url = pool.connect_options().to_url_lossy();
        let mut listener = sqlx::postgres::PgListener::connect(url.as_str()).await.unwrap();
        listener.listen("rakazo_events").await.unwrap();

        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/connect",
            json!({ "provider": "openai", "credentialId": cred, "modelId": "gpt-5.5" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let connected = &body["json"];
        assert_eq!(connected["id"], cred);
        assert_eq!(connected["label"], "Seed");
        assert_eq!(connected["isDefault"], true);
        assert_eq!(connected["modelId"], "gpt-5.5");
        assert_eq!(connected["hasKey"], true);

        // The main role choice now names this connection.
        assert_eq!(
            count(
                &pool,
                r#"SELECT COUNT(*) FROM user_model_role_choices
                   WHERE "userId" = $1 AND role = 'main' AND provider = 'openai'
                     AND "modelId" = 'gpt-5.5' AND "credentialId" = $2"#,
                &[&fx.user, &cred],
            )
            .await,
            1
        );
        // Its own preference holds the model too.
        assert_eq!(
            count(
                &pool,
                r#"SELECT COUNT(*) FROM user_model_preferences
                   WHERE "userId" = $1 AND "credentialId" = $2 AND "modelId" = 'gpt-5.5'"#,
                &[&fx.user, &cred],
            )
            .await,
            1
        );
        // The secret rotated: the old row is gone, the credential
        // points at a fresh one holding the same key.
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM secrets WHERE id = $1", &[&secret]).await,
            0
        );
        let new_secret: String =
            sqlx::query_scalar("SELECT \"secretId\" FROM user_model_credentials WHERE id = $1")
                .bind(&cred)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_ne!(new_secret, secret);
        let ciphertext: String =
            sqlx::query_scalar("SELECT ciphertext FROM secrets WHERE id = $1")
                .bind(&new_secret)
                .fetch_one(&pool)
                .await
                .unwrap();
        let opened = rakazo_auth::secret_seal::open_secret(ENCRYPTION_KEY, &new_secret, &ciphertext)
            .expect("new secret opens");
        assert_eq!(opened, "sk-seed-key-1234");

        // The preferences change was published on the events channel.
        let scope = format!("space-changes:preferences:{}", fx.user);
        let mut heard = false;
        for _ in 0..16 {
            match tokio::time::timeout(std::time::Duration::from_secs(2), listener.recv()).await {
                Ok(Ok(notification)) if notification.payload().contains(&scope) => {
                    heard = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                Ok(Err(error)) => panic!("listener error {error}"),
                Err(_) => break,
            }
        }
        assert!(heard, "preferences publish heard on rakazo_events");
    })
    .await;
}

#[tokio::test]
async fn connect_validation_order_and_target_guards() {
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture(&pool, "validate").await;
        let app = mount(&pool, &fx);
        let (anthropic_cred, _) =
            seed_credential(&pool, &mut fx, "anthropic", "Claude", "sk-ant-key-12345").await;

        let cases: Vec<(Value, StatusCode, &str)> = vec![
            (
                json!({ "provider": "", "apiKey": "12345678" }),
                StatusCode::BAD_REQUEST,
                "provider is required",
            ),
            (
                json!({ "provider": "openai-compatible", "modelId": "m1", "apiKey": "12345678" }),
                StatusCode::BAD_REQUEST,
                "Base URL is required for OpenAI-compatible models",
            ),
            (
                json!({ "provider": "openai", "cli": true, "apiKey": "12345678" }),
                StatusCode::BAD_REQUEST,
                "CLI connections use the CLI's own sign-in, not an API key",
            ),
            (
                json!({ "provider": "openai", "apiKey": "abc" }),
                StatusCode::BAD_REQUEST,
                "API key must contain at least 8 characters",
            ),
            (
                json!({ "provider": "openai", "credentialId": "missing-cred", "modelId": "gpt-5.5" }),
                StatusCode::NOT_FOUND,
                "Connection not found",
            ),
            (
                json!({ "provider": "openai", "credentialId": anthropic_cred, "modelId": "gpt-5.5" }),
                StatusCode::NOT_FOUND,
                "Connection not found",
            ),
        ];
        for (input, want_status, want_message) in cases {
            let (status, body) = post(&app, &fx.space, "/rpc/models/connect", input).await;
            assert_eq!(status, want_status, "{body}");
            assert_eq!(body["message"], want_message, "{body}");
        }
    })
    .await;
}

#[tokio::test]
async fn disconnect_one_clears_choices_and_secret() {
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture(&pool, "disc1").await;
        let app = mount(&pool, &fx);
        let (cred1, secret1) =
            seed_credential(&pool, &mut fx, "openai", "One", "sk-disc-one-123").await;
        let (cred2, secret2) =
            seed_credential(&pool, &mut fx, "openai", "Two", "sk-disc-two-123").await;
        seed_main(
            &pool,
            &fx,
            "openai",
            "gpt-5.5",
            Some(cred1.clone()),
            None,
        )
        .await;
        seed_preference(&pool, &fx, &cred1, Some("gpt-5.5"), None).await;

        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/disconnect",
            json!({ "provider": "openai", "credentialId": cred1 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);

        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM user_model_credentials WHERE id = $1", &[cred1.as_str()])
                .await,
            0
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM secrets WHERE id = $1", &[secret1.as_str()]).await,
            0
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM user_model_credentials WHERE id = $1", &[cred2.as_str()])
                .await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM secrets WHERE id = $1", &[secret2.as_str()]).await,
            1
        );
        assert_eq!(
            count(
                &pool,
                r#"SELECT COUNT(*) FROM user_model_role_choices WHERE "userId" = $1"#,
                &[fx.user.as_str()],
            )
            .await,
            0
        );
        assert_eq!(
            count(
                &pool,
                r#"SELECT COUNT(*) FROM user_model_preferences WHERE "userId" = $1"#,
                &[fx.user.as_str()],
            )
            .await,
            0
        );

        // Disconnecting again is a no-op success.
        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/disconnect",
            json!({ "provider": "openai", "credentialId": cred1 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
    })
    .await;
}

#[tokio::test]
async fn disconnect_provider_keeps_shared_secret() {
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture(&pool, "discall").await;
        let app = mount(&pool, &fx);
        let (cred1, secret1) =
            seed_credential(&pool, &mut fx, "openai", "One", "sk-all-one-1234").await;
        let (cred2, secret2) =
            seed_credential(&pool, &mut fx, "openai", "Two", "sk-all-two-1234").await;
        let cred3 = seed_credential_on_secret(&pool, &mut fx, "anthropic", "Claude", &secret2).await;
        // An unpinned openai main choice goes with the last connection.
        seed_main(&pool, &fx, "openai", "gpt-5.5", None, None).await;

        let (status, body) = post(
            &app,
            &fx.space,
            "/rpc/models/disconnect",
            json!({ "provider": "openai" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM user_model_credentials WHERE id = $1", &[cred1.as_str()])
                .await,
            0
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM user_model_credentials WHERE id = $1", &[cred2.as_str()])
                .await,
            0
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM user_model_credentials WHERE id = $1", &[cred3.as_str()])
                .await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM secrets WHERE id = $1", &[secret1.as_str()]).await,
            0
        );
        // The shared secret survives: the anthropic connection uses it.
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM secrets WHERE id = $1", &[secret2.as_str()]).await,
            1
        );
        assert_eq!(
            count(
                &pool,
                r#"SELECT COUNT(*) FROM user_model_role_choices WHERE "userId" = $1 AND provider = 'openai'"#,
                &[fx.user.as_str()],
            )
            .await,
            0
        );
    })
    .await;
}
