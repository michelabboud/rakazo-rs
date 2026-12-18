//! MOD-5 gated PG acceptance: the Space model catalog over
//! Postgres — `models.list` and `models.forRole` with refused
//! providers never opened, settings describing listed-only models,
//! provider failures that never fail the list, per-account serving
//! connections, saved bot choices keeping retired entries, role
//! narrowing, two members in one Space, and damaged secrets.
//!
//! The provider probe runs against a local HTTP server through a
//! fake live source (the bundled catalog pins https probe URLs, so
//! a local server cannot be the pinned endpoint); the ChatGPT
//! lists come from a fake source keyed by account id, mirroring
//! the TS dependency injection.

#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

use rakazo_adapters::models::catalog::{Catalog, CatalogEnv};
use rakazo_adapters::models::codex_catalog::{CodexCatalogAccount, CodexCatalogModel};
use rakazo_adapters::models::model_list::{list_models, ListInput};
use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::models_pg::live_lists::{
    CodexLiveLists, ProviderListQuery, ProviderLiveLists,
};
use rakazo_api::models_pg::ModelsPgState;
use rakazo_api::rpc_models_pg::router_with_guard;
use rakazo_contracts::ids::{Actor, Id};
use rakazo_contracts::model_secret::{
    serialize_model_secret, OAuthCredential, StoredModelSecret,
};
use rakazo_contracts::models::{ModelContextLimits, ModelSettings};
use rakazo_db::model_connections::rows::{insert_credential, insert_secret};
use rakazo_db::model_connections::NewCredential;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const ENCRYPTION_KEY: &str = "test-encryption-key-for-mod5-pg-tests";

fn set_env() {
    // SAFETY: gated tests own the process env and run one at a time.
    unsafe {
        std::env::set_var("ENCRYPTION_KEY", ENCRYPTION_KEY);
        std::env::set_var("BETTER_AUTH_SECRET", "mod5-pg-test-secret-0123456789");
        std::env::remove_var("RAKAZO_MODEL_PROVIDER_ALLOWLIST");
        std::env::remove_var("AGENT_RUNTIME");
        std::env::remove_var("RAKAZO_LIVE_MODEL_CATALOG");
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
    seq: u64,
}

impl Fixture {
    fn next_id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        format!("{prefix}-mod5-{}-{}", nonce(), self.seq)
    }
}

fn actor_ctx(user: &str, space: &str) -> ActorContext {
    ActorContext {
        actor: Actor {
            user_id: Id::new(user.to_owned()).unwrap(),
            space_id: Id::new(space.to_owned()).unwrap(),
            email: format!("{user}@example.test"),
            is_deployment_owner: false,
        },
        session_id: Some("session_1".into()),
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    }
}

fn mount(pool: &PgPool, members: &[(&str, &str, &str)]) -> axum::Router {
    mount_with_state(
        ModelsPgState::new(pool.clone()),
        members,
    )
}

fn mount_with_state(
    state: ModelsPgState,
    members: &[(&str, &str, &str)],
) -> axum::Router {
    set_env();
    let mut tokens = HashMap::new();
    for (token, user, space) in members {
        tokens.insert((*token).to_owned(), actor_ctx(user, space));
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    router_with_guard(state, guard)
}

async fn post(
    app: &axum::Router,
    space: &str,
    token: Option<&str>,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .header("x-rakazo-space-id", space);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(
            builder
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
        seq: 0,
    }
}

fn api_key_secret(key: &str) -> StoredModelSecret {
    StoredModelSecret::ApiKey {
        key: key.to_owned(),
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
    }
}

async fn seed_credential(
    pool: &PgPool,
    fx: &mut Fixture,
    provider: &str,
    secret: &StoredModelSecret,
) -> (String, String) {
    let cred_id = fx.next_id("mconn");
    let secret_id = fx.next_id("mcsecret");
    let plaintext = serialize_model_secret(secret);
    let sealed = rakazo_auth::secret_seal::seal_secret(ENCRYPTION_KEY, &secret_id, &plaintext);
    seed_credential_ciphertext(pool, fx, &cred_id, &secret_id, provider, &sealed).await;
    (cred_id, secret_id)
}

async fn seed_credential_ciphertext(
    pool: &PgPool,
    fx: &Fixture,
    cred_id: &str,
    secret_id: &str,
    provider: &str,
    ciphertext: &str,
) {
    let mut tx = pool.begin().await.unwrap();
    insert_secret(&mut tx, secret_id, &fx.user, ciphertext)
        .await
        .unwrap();
    insert_credential(
        &mut tx,
        &NewCredential {
            id: cred_id.to_owned(),
            user_id: fx.user.clone(),
            provider: provider.to_owned(),
            label: "Conn".to_owned(),
            secret_id: secret_id.to_owned(),
            supports_images: false,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

fn bundled_catalog() -> Catalog {
    Catalog::load(&CatalogEnv::default()).expect("bundled catalog loads")
}

fn entry_ids(list: &[Value]) -> HashSet<String> {
    list.iter()
        .filter_map(|entry| {
            let provider = entry["provider"].as_str()?;
            let id = entry["id"].as_str()?;
            Some(format!("{provider}:{id}"))
        })
        .collect()
}

fn find_entry<'a>(list: &'a [Value], provider: &str, id: &str) -> Option<&'a Value> {
    list.iter()
        .find(|entry| entry["provider"].as_str() == Some(provider) && entry["id"].as_str() == Some(id))
}

// --- fake live sources -------------------------------------------------

#[derive(Clone)]
enum ProbeBehavior {
    List(Vec<String>),
    Fail500,
    Delay(u64, Vec<String>),
}

/// A provider live source that really probes the local server with
/// the MOD-2 list call, using an explicit base URL.
struct LocalProbeSource {
    base_url: String,
    behavior: ProbeBehavior,
}

impl ProviderLiveLists for LocalProbeSource {
    fn enabled(&self) -> bool {
        true
    }
    fn list(&self, query: ProviderListQuery) -> BoxFuture<'static, Option<Vec<String>>> {
        let base_url = self.base_url.clone();
        let behavior = self.behavior.clone();
        Box::pin(async move {
            if let ProbeBehavior::Fail500 = behavior {
                return None;
            }
            let input = ListInput {
                base_url,
                api_key: query.api_key.clone(),
                headers: None,
                api_protocol: None,
                catalog_probe: true,
            };
            match list_models(&query.http, &query.policy, &input).await {
                Ok(ids) => Some(ids),
                Err(_) => None,
            }
        })
    }
}

/// A ChatGPT live source answering per account id.
struct FakeCodexSource {
    by_account: HashMap<String, Vec<CodexCatalogModel>>,
}

impl CodexLiveLists for FakeCodexSource {
    fn list(
        &self,
        _user_id: String,
        account: Arc<dyn CodexCatalogAccount>,
    ) -> BoxFuture<'static, Option<Vec<CodexCatalogModel>>> {
        let models = self.by_account.get(account.account_id()).cloned();
        Box::pin(async move { models })
    }
}

fn codex_model(slug: &str) -> CodexCatalogModel {
    CodexCatalogModel {
        slug: slug.to_owned(),
        reasoning_efforts: Vec::new(),
        context_window: None,
        supports_images: None,
        supports_fast_tier: false,
    }
}

/// Minimal HTTP/1.1 server for the probe: answers every request
/// with the same canned model list (or failure, or after a delay).
async fn serve_models(behavior: ProbeBehavior) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let behavior = behavior.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut received = Vec::new();
                loop {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            received.extend_from_slice(&buf[..n]);
                            if received.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                if let ProbeBehavior::Delay(ms, _) = behavior {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                let (status, body) = match &behavior {
                    ProbeBehavior::List(ids) | ProbeBehavior::Delay(_, ids) => {
                        let data: Vec<Value> = ids
                            .iter()
                            .map(|id| json!({ "id": id, "object": "model" }))
                            .collect();
                        (
                            "200 OK",
                            json!({ "object": "list", "data": data }).to_string(),
                        )
                    }
                    ProbeBehavior::Fail500 => ("500 Internal Server Error", String::from("{}")),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/v1"), handle)
}

#[tokio::test]
async fn no_connection_matches_bundled_availability() {
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&pool, "golden").await;
        let app = mount(&pool, &[("tok", &fx.user, &fx.space)]);
        let (status, body) = post(&app, &fx.space, Some("tok"), "/rpc/models/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();

        let catalog = bundled_catalog();
        let available = catalog.available_for(
            &rakazo_adapters::models::allowlist::ProviderAllowlist::unrestricted(),
            &HashMap::new(),
            &HashMap::new(),
        );
        let expected: HashSet<String> = catalog
            .offered(&available, &HashSet::new())
            .iter()
            .map(|entry| format!("{}:{}", entry.provider, entry.id))
            .collect();
        assert_eq!(entry_ids(&list), expected);
        for entry in &list {
            assert_ne!(entry.get("managed"), Some(&Value::Bool(true)));
            assert!(entry.get("creditOfferingId").is_none_or(|v| v.is_null()));
        }
    })
    .await;
}

#[tokio::test]
async fn live_unknown_model_lists_with_saved_settings() {
    pg_test_schema::with_schema(async |pool| {
        set_env();
        // SAFETY: the probe policy reads this flag when state is built.
        unsafe {
            std::env::set_var("MCP_ALLOW_PRIVATE_ENDPOINT", "true");
        }
        let catalog = bundled_catalog();
        let bundled: Vec<String> = catalog
            .entries(&rakazo_adapters::models::allowlist::ProviderAllowlist::unrestricted())
            .into_iter()
            .filter(|entry| entry.provider == "deepseek")
            .map(|entry| entry.id)
            .collect();
        assert!(!bundled.is_empty(), "deepseek has bundled models");
        let unknown = "deepseek-live-new-1";
        let mut listed = bundled.clone();
        listed.push(unknown.to_owned());
        let (base_url, server) = serve_models(ProbeBehavior::List(listed)).await;

        let mut fx = fixture(&pool, "live").await;
        let mut secret = api_key_secret("sk-deepseek-live-1");
        if let StoredModelSecret::ApiKey { models, .. } = &mut secret {
            *models = Some(vec![(
                unknown.to_owned(),
                ModelSettings {
                    reasoning: Some(true),
                    ..ModelSettings::default()
                },
            )]);
        }
        seed_credential(&pool, &mut fx, "deepseek", &secret).await;

        let mut state = ModelsPgState::new(pool.clone());
        state.provider_live = Arc::new(LocalProbeSource {
            base_url,
            behavior: ProbeBehavior::List(Vec::new()),
        });
        let app = mount_with_state(state, &[("tok", &fx.user, &fx.space)]);
        let (status, body) = post(&app, &fx.space, Some("tok"), "/rpc/models/list", json!({})).await;
        server.abort();
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();
        let entry = find_entry(&list, "deepseek", unknown).expect("live unknown model listed");
        assert_eq!(entry["live"], true);
        let caps = &entry["defaultCapabilities"];
        assert!(caps.is_object(), "saved settings describe the live entry: {entry}");
        let levels = entry["thinkingLevels"].as_array().expect("thinking levels");
        assert!(!levels.is_empty(), "reasoning levels derived: {entry}");
        for bundled_id in &bundled {
            assert!(
                find_entry(&list, "deepseek", bundled_id).is_some(),
                "bundled {bundled_id} retained"
            );
        }
        unsafe {
            std::env::remove_var("MCP_ALLOW_PRIVATE_ENDPOINT");
        }
    })
    .await;
}

#[tokio::test]
async fn provider_failures_never_fail_the_list() {
    pg_test_schema::with_schema(async |pool| {
        set_env();
        unsafe {
            std::env::set_var("MCP_ALLOW_PRIVATE_ENDPOINT", "true");
        }
        let mut fx = fixture(&pool, "fail").await;
        seed_credential(&pool, &mut fx, "deepseek", &api_key_secret("sk-deepseek-fail-1")).await;
        let catalog = bundled_catalog();
        let bundled: Vec<String> = catalog
            .entries(&rakazo_adapters::models::allowlist::ProviderAllowlist::unrestricted())
            .into_iter()
            .filter(|entry| entry.provider == "deepseek")
            .map(|entry| entry.id)
            .collect();

        // Down: nothing listening on the probe address.
        let down_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let down_addr = down_listener.local_addr().unwrap();
        drop(down_listener);
        let mut state = ModelsPgState::new(pool.clone());
        state.provider_live = Arc::new(LocalProbeSource {
            base_url: format!("http://{down_addr}/v1"),
            behavior: ProbeBehavior::List(Vec::new()),
        });
        let app = mount_with_state(state, &[("tok", &fx.user, &fx.space)]);
        let (status, body) = post(&app, &fx.space, Some("tok"), "/rpc/models/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();
        for bundled_id in &bundled {
            assert!(find_entry(&list, "deepseek", bundled_id).is_some());
        }

        // Server error.
        let (base_url, server) = serve_models(ProbeBehavior::Fail500).await;
        let mut state = ModelsPgState::new(pool.clone());
        state.provider_live = Arc::new(LocalProbeSource {
            base_url,
            behavior: ProbeBehavior::Fail500,
        });
        let app = mount_with_state(state, &[("tok", &fx.user, &fx.space)]);
        let (status, body) = post(&app, &fx.space, Some("tok"), "/rpc/models/list", json!({})).await;
        server.abort();
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();
        for bundled_id in &bundled {
            assert!(find_entry(&list, "deepseek", bundled_id).is_some());
        }

        // Slow beyond the probe deadline: bounded wait, cards remain.
        let (base_url, server) = serve_models(ProbeBehavior::Delay(7_000, bundled.clone())).await;
        let mut state = ModelsPgState::new(pool.clone());
        state.provider_live = Arc::new(LocalProbeSource {
            base_url,
            behavior: ProbeBehavior::Delay(7_000, Vec::new()),
        });
        let app = mount_with_state(state, &[("tok", &fx.user, &fx.space)]);
        let started = std::time::Instant::now();
        let (status, body) = post(&app, &fx.space, Some("tok"), "/rpc/models/list", json!({})).await;
        let elapsed = started.elapsed();
        server.abort();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(elapsed < Duration::from_secs(9), "bounded wait, took {elapsed:?}");
        let list = body["json"].as_array().expect("list").clone();
        for bundled_id in &bundled {
            assert!(find_entry(&list, "deepseek", bundled_id).is_some());
        }
        unsafe {
            std::env::remove_var("MCP_ALLOW_PRIVATE_ENDPOINT");
        }
    })
    .await;
}

#[tokio::test]
async fn two_codex_accounts_carry_only_serving_credential_ids() {
    pg_test_schema::with_schema(async |pool| {
        set_env();
        let catalog = bundled_catalog();
        let codex_ids: Vec<String> = catalog
            .entries(&rakazo_adapters::models::allowlist::ProviderAllowlist::unrestricted())
            .into_iter()
            .filter(|entry| entry.provider == "openai-codex")
            .map(|entry| entry.id)
            .collect();
        assert!(codex_ids.len() >= 2, "codex bundled ids: {codex_ids:?}");
        let known = codex_ids[0].clone();
        let unique = "gpt-live-unique-1".to_owned();

        let mut fx = fixture(&pool, "codex").await;
        let expires_ms = 4_102_444_800_000.0;
        let oauth_secret = |account: &str| StoredModelSecret::Oauth {
            credential: Some(OAuthCredential::new(
                "access-token-value".to_owned(),
                "refresh-token-value".to_owned(),
                expires_ms,
                vec![("accountId".to_owned(), Value::String(account.to_owned()))],
            )),
            reconnect_required: false,
            max_tokens: None,
            models: None,
        };
        // Older account first; the newer one governs the provider slot.
        let (cred_old, _) = seed_credential(&pool, &mut fx, "openai-codex", &oauth_secret("acct-old")).await;
        let (cred_new, _) = seed_credential(&pool, &mut fx, "openai-codex", &oauth_secret("acct-new")).await;

        let mut by_account: HashMap<String, Vec<CodexCatalogModel>> = HashMap::new();
        by_account.insert(
            "acct-new".to_owned(),
            vec![codex_model(&known), codex_model(&unique)],
        );
        by_account.insert("acct-old".to_owned(), vec![codex_model(&known)]);

        let mut state = ModelsPgState::new(pool.clone());
        state.codex_live = Arc::new(FakeCodexSource { by_account });
        let app = mount_with_state(state, &[("tok", &fx.user, &fx.space)]);
        let (status, body) = post(&app, &fx.space, Some("tok"), "/rpc/models/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();

        let unique_entry = find_entry(&list, "openai-codex", &unique).expect("unique live entry");
        let credential_ids = unique_entry["credentialIds"]
            .as_array()
            .expect("credential ids narrow the two accounts");
        assert_eq!(credential_ids.len(), 1, "{unique_entry}");
        assert_eq!(credential_ids[0].as_str(), Some(cred_new.as_str()));
        assert_ne!(credential_ids[0].as_str(), Some(cred_old.as_str()));

        let known_entry = find_entry(&list, "openai-codex", &known).expect("known codex entry");
        assert!(
            known_entry.get("credentialIds").is_none_or(|v| v.is_null()),
            "both accounts serve the known model: {known_entry}"
        );
    })
    .await;
}

#[tokio::test]
async fn allowlist_refused_provider_secrets_never_open() {
    pg_test_schema::with_schema(async |pool| {
        set_env();
        let mut fx = fixture(&pool, "allow").await;
        // Only an anthropic connection, with an unreadable secret.
        let cred_id = fx.next_id("mconn");
        let secret_id = fx.next_id("mcsecret");
        seed_credential_ciphertext(&pool, &fx, &cred_id, &secret_id, "anthropic", "not-sealed").await;

        let app = mount(&pool, &[("tok", &fx.user, &fx.space)]);
        // The handlers read both values per request; mount() reset
        // them, so set the refusal and drop the key now.
        unsafe {
            std::env::set_var("RAKAZO_MODEL_PROVIDER_ALLOWLIST", "openai");
            std::env::remove_var("ENCRYPTION_KEY");
        }
        let (status, body) = post(&app, &fx.space, Some("tok"), "/rpc/models/list", json!({})).await;
        unsafe {
            std::env::set_var("ENCRYPTION_KEY", ENCRYPTION_KEY);
            std::env::remove_var("RAKAZO_MODEL_PROVIDER_ALLOWLIST");
        }
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();
        // Status OK already proves the unreadable secret never
        // opened (opening it would fail the read). Unmanaged
        // anthropic entries may still list; the refused
        // credential must contribute no credential-backed entry.
        assert!(
            list.iter().all(|entry| {
                entry["provider"] != "anthropic"
                    || entry["credentialIds"].is_null()
                    || entry["credentialIds"].as_array().is_none_or(|ids| ids.is_empty())
            }),
            "refused provider contributes no credential-backed entry"
        );
    })
    .await;
}

#[tokio::test]
async fn hidden_model_lists_after_bot_saved_it() {
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture(&pool, "hidden").await;
        let app = mount(&pool, &[("tok", &fx.user, &fx.space)]);
        let catalog = bundled_catalog();
        let hidden = catalog
            .entries(&rakazo_adapters::models::allowlist::ProviderAllowlist::unrestricted())
            .into_iter()
            .find(|entry| catalog.hidden(&entry.provider, &entry.id))
            .expect("bundled catalog has a hidden entry");

        // A connection for the hidden entry's provider is what makes
        // the read load saved choices at all (the lazy condition).
        seed_credential(&pool, &mut fx, &hidden.provider, &api_key_secret("sk-hidden-key-12")).await;
        let (status, body) = post(&app, &fx.space, Some("tok"), "/rpc/models/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();
        assert!(
            find_entry(&list, &hidden.provider, &hidden.id).is_none(),
            "hidden entry absent before any saved choice"
        );

        sqlx::query(
            r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $2, 'Org', now())
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&fx.space)
        .bind(format!("slug-{}", fx.space))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdAt")
               VALUES ($1, $1, 'Default', true, now())
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&fx.space)
        .execute(&pool)
        .await
        .unwrap();
        let bot_id = fx.next_id("bot");
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "modelProvider", "modelId", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'Bot', 'blue', 'shared', $4, $5, now(), now())"#,
        )
        .bind(&bot_id)
        .bind(&fx.space)
        .bind(&fx.user)
        .bind(&hidden.provider)
        .bind(&hidden.id)
        .execute(&pool)
        .await
        .unwrap();

        let (status, body) = post(&app, &fx.space, Some("tok"), "/rpc/models/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();
        assert!(
            find_entry(&list, &hidden.provider, &hidden.id).is_some(),
            "bot's saved choice keeps the hidden entry listed"
        );
    })
    .await;
}

#[tokio::test]
async fn for_role_narrows_by_role() {
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&pool, "roles").await;
        let app = mount(&pool, &[("tok", &fx.user, &fx.space)]);

        let decision = rakazo_adapters::models::decision::decision_model_catalog()
            .into_iter()
            .next()
            .expect("decision models exist");

        let (status, body) = post(
            &app,
            &fx.space,
            Some("tok"),
            "/rpc/models/forRole",
            json!({ "role": "approval" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();
        let entry = find_entry(&list, &decision.provider, &decision.id)
            .expect("decision entry listed for approval");
        assert_eq!(entry["protocol"], "decisions");

        let (status, body) = post(
            &app,
            &fx.space,
            Some("tok"),
            "/rpc/models/forRole",
            json!({ "role": "computer" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["json"].as_array().expect("list").clone();
        for entry in &list {
            assert_ne!(entry["images"], Value::Bool(false), "computer entry sees images: {entry}");
        }
        assert!(
            find_entry(&list, &decision.provider, &decision.id).is_none(),
            "decision models do not suit the computer role"
        );

        let (status, body) = post(
            &app,
            &fx.space,
            Some("tok"),
            "/rpc/models/forRole",
            json!({ "role": "bogus" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    })
    .await;
}

#[tokio::test]
async fn two_members_differ_and_signed_out_is_refused() {
    pg_test_schema::with_schema(async |pool| {
        set_env();
        let run = nonce();
        let user_a = format!("user-a-{run}");
        let user_b = format!("user-b-{run}");
        let space = format!("space-shared-{run}");
        seed_user(&pool, &user_a).await;
        seed_user(&pool, &user_b).await;
        let mut fx = Fixture {
            user: user_a.clone(),
            space: space.clone(),
            seq: 0,
        };
        let catalog = bundled_catalog();
        let known = catalog
            .entries(&rakazo_adapters::models::allowlist::ProviderAllowlist::unrestricted())
            .into_iter()
            .find(|entry| entry.provider == "openai-codex")
            .map(|entry| entry.id)
            .expect("codex bundled entry");
        let unique = "gpt-member-unique-1".to_owned();
        let secret = StoredModelSecret::Oauth {
            credential: Some(OAuthCredential::new(
                "access-token-value".to_owned(),
                "refresh-token-value".to_owned(),
                4_102_444_800_000.0,
                vec![("accountId".to_owned(), Value::String("acct-a".to_owned()))],
            )),
            reconnect_required: false,
            max_tokens: None,
            models: None,
        };
        seed_credential(&pool, &mut fx, "openai-codex", &secret).await;

        let mut by_account: HashMap<String, Vec<CodexCatalogModel>> = HashMap::new();
        by_account.insert(
            "acct-a".to_owned(),
            vec![codex_model(&known), codex_model(&unique)],
        );
        let mut state = ModelsPgState::new(pool.clone());
        state.codex_live = Arc::new(FakeCodexSource { by_account });
        let app = mount_with_state(
            state,
            &[("tok-a", &user_a, &space), ("tok-b", &user_b, &space)],
        );

        let (status, body) = post(&app, &space, Some("tok-a"), "/rpc/models/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list_a = body["json"].as_array().expect("list").clone();
        assert!(
            find_entry(&list_a, "openai-codex", &unique).is_some(),
            "member with the account sees its live entry"
        );

        let (status, body) = post(&app, &space, Some("tok-b"), "/rpc/models/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list_b = body["json"].as_array().expect("list").clone();
        assert!(
            find_entry(&list_b, "openai-codex", &unique).is_none(),
            "member without the connection does not"
        );

        let (status, body) = post(&app, &space, None, "/rpc/models/list", json!({})).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    })
    .await;
}

#[tokio::test]
async fn damaged_secret_lists_and_missing_key_is_503() {
    pg_test_schema::with_schema(async |pool| {
        set_env();
        let mut fx = fixture(&pool, "damaged").await;
        let cred_id = fx.next_id("mconn");
        let secret_id = fx.next_id("mcsecret");
        seed_credential_ciphertext(&pool, &fx, &cred_id, &secret_id, "openai", "garbage-not-sealed").await;
        let app = mount(&pool, &[("tok", &fx.user, &fx.space)]);

        let (status, body) = post(&app, &fx.space, Some("tok"), "/rpc/models/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        unsafe {
            std::env::remove_var("ENCRYPTION_KEY");
        }
        let (status, body) = post(&app, &fx.space, Some("tok"), "/rpc/models/list", json!({})).await;
        unsafe {
            std::env::set_var("ENCRYPTION_KEY", ENCRYPTION_KEY);
        }
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    })
    .await;
}
