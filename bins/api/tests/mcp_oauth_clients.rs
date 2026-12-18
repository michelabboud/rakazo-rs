//! CON-29 gated PG proof: MCP OAuth keys and dynamic client
//! registration on the shared Postgres schema — JWKS minting (S2/S5),
//! the TS-sealed row interop (S1/S3), registration texts and order
//! (R1–R10), stored-hash/clear-secret split (R11/R12), pruning (R13),
//! the resource seed (Q1), the register limit (L1), feature-off (K0),
//! and the discovery documents (P1–P3).

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "test-secret-for-pg-tests-only-0123456789";
const WEB_ORIGIN: &str = "https://web.example.test";
const AUTH_BASE: &str = "https://auth.example.test/api/auth";
const RESOURCE: &str = "https://web.example.test/api/mcp";

const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
    ("WEB_ORIGIN", WEB_ORIGIN),
    ("BETTER_AUTH_URL", "https://auth.example.test"),
];

/// SAFETY: gated tests own the process env and run one at a time.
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
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

async fn register(
    client: &reqwest::Client,
    base: &str,
    body: Value,
) -> (u16, Value, reqwest::header::HeaderMap) {
    let res = client
        .post(format!("{base}/api/auth/oauth2/register"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let headers = res.headers().clone();
    let value = res.json::<Value>().await.unwrap_or(Value::Null);
    (status, value, headers)
}

fn assert_oauth_error(got: &(u16, Value, reqwest::header::HeaderMap), status: u16, error: &str, description: Option<&str>) {
    assert_eq!(got.0, status, "status for {error}: {}", got.1);
    assert_eq!(got.1["error"], error, "body: {}", got.1);
    match description {
        Some(text) => assert_eq!(got.1["error_description"], text, "body: {}", got.1),
        None => assert!(got.1.get("error_description").is_none(), "body: {}", got.1),
    }
}

#[tokio::test]
async fn jwks_empty_table_creates_one_row_and_hides_private() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();

        let res = client.get(format!("{base}/api/auth/jwks")).send().await.unwrap();
        assert_eq!(res.status(), 200);
        let doc: Value = res.json().await.unwrap();
        let keys = doc["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 1);
        let key = &keys[0];
        assert_eq!(key["alg"], "EdDSA");
        assert_eq!(key["kty"], "OKP");
        assert!(key["kid"].as_str().is_some_and(|kid| !kid.is_empty()));
        assert!(key.get("d").is_none(), "no private member: {key}");

        // Second read reuses the row (no duplicate minting).
        let res = client.get(format!("{base}/api/auth/jwks")).send().await.unwrap();
        let doc2: Value = res.json().await.unwrap();
        assert_eq!(doc2["keys"][0]["kid"], key["kid"]);

        let row = sqlx::query("SELECT COUNT(*) AS n FROM jwks")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.get::<i64, _>("n"), 1);
        let stored: String = sqlx::query("SELECT \"privateKey\" AS pk FROM jwks")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get("pk");
        // The column is a JSON string of sealed text, never the key.
        let unquoted: String = serde_json::from_str(&stored).expect("JSON string column");
        assert!(unquoted.chars().all(|c| c.is_ascii_hexdigit()), "sealed hex");
        assert!(!stored.contains("\"d\""), "no readable private member");
    })
    .await;
}

#[tokio::test]
async fn ts_sealed_row_opens_signs_and_verifies() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        // Row in the exact TS form (see keys.rs unit fixture).
        sqlx::query(
            "INSERT INTO jwks (id, \"publicKey\", \"privateKey\", \"createdAt\", \"expiresAt\", alg, crv) \
             VALUES ($1, $2, $3, statement_timestamp(), NULL, 'EdDSA', 'Ed25519')",
        )
        .bind("ts-fixture-key")
        .bind(r#"{"kty":"OKP","crv":"Ed25519","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"}"#)
        .bind("\"5a237dc47c87c79116a8f8008f48169ed2dfb51c7afebae884cd94e919395e5216aa11d7c683263ceabb917a6455f91276c061f8de02d564bce25e97bfbc56175ecf370cc712e36a47a5e9e0a59814410f75c2983145f89104a473e446325e6b3555c42273ff4e595d4db2462d8ed26b422769f43901c49c674f42855f13ad92c2aeecda0740eb20095d78c33386affe84d55a2938b84c334c5ef5ed95c9d79fd3b7c2249b789f3792\"")
        .execute(&pool)
        .await
        .unwrap();

        let mcp = rakazo_api::mcp_oauth::McpOAuth::from_process(pool.clone(), AUTH_BASE)
            .expect("feature resolves");
        let claims = json!({
            "iss": "https://auth.example.test",
            "aud": RESOURCE,
            "sub": "user-1",
            "exp": 4102444800u64,
        });
        let token = mcp.sign_access_token(&claims).await.expect("signs with TS row");
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let decode = |text: &str| {
            let mut padded = text.to_string();
            while !padded.len().is_multiple_of(4) {
                padded.push('=');
            }
            base64::engine::general_purpose::URL_SAFE.decode(padded).unwrap()
        };
        let header: Value = serde_json::from_slice(&decode(parts[0])).unwrap();
        assert_eq!(header["kid"], "ts-fixture-key");
        assert_eq!(header["typ"], "at+jwt");
        let public = json!({
            "kty": "OKP", "crv": "Ed25519",
            "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo",
        });
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        assert_eq!(
            rakazo_api::mcp_oauth::jws::verify_jws(
                rakazo_api::mcp_oauth::jws::JwsAlg::EdDsa,
                &public,
                signing_input.as_bytes(),
                &decode(parts[2]),
            ),
            Ok(())
        );
        let keys = mcp.own_keys().await.expect("own keys");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0]["kid"], "ts-fixture-key");
    })
    .await;
}

#[tokio::test]
async fn registration_happy_path_hash_and_scope_split() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();

        let (status, body, headers) = register(
            &client,
            &base,
            json!({
                "redirect_uris": ["https://app.example.test/cb"],
                "client_name": "Connector",
                "scope": "mcp:use",
                "grant_types": ["authorization_code"],
            }),
        )
        .await;
        assert_eq!(status, 201, "body: {body}");
        assert_eq!(
            headers
                .get("cache-control")
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let clear = body["client_secret"].as_str().expect("clear secret");
        assert_eq!(clear.len(), 32);
        assert!(clear.chars().all(|c| c.is_ascii_alphabetic()));
        assert_eq!(body["client_secret_expires_at"], 0);
        assert_eq!(body["scope"], "mcp:use offline_access");
        assert_eq!(body["grant_types"], json!(["authorization_code"]));
        assert_eq!(body["response_types"], json!(["code"]));
        assert_eq!(body["application_type"], "web");
        assert_eq!(body["resources"], json!([RESOURCE]));
        assert_eq!(body["disabled"], false);
        let client_id = body["client_id"].as_str().unwrap().to_string();
        assert_eq!(client_id.len(), 32);

        // Stored: hash only, both scopes, link row present.
        let expected_hash = URL_SAFE_NO_PAD.encode(Sha256::digest(clear.as_bytes()));
        let row = sqlx::query(
            "SELECT \"clientSecret\" AS secret, scopes, \"userId\" AS owner \
             FROM \"oauthClient\" WHERE \"clientId\" = $1",
        )
        .bind(&client_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.get::<String, _>("secret"), expected_hash);
        assert_eq!(
            row.get::<Vec<String>, _>("scopes"),
            vec!["mcp:use".to_string(), "offline_access".to_string()]
        );
        assert!(row.get::<Option<String>, _>("owner").is_none());
        let link = sqlx::query(
            "SELECT COUNT(*) AS n FROM \"oauthClientResource\" \
             WHERE \"clientId\" = $1 AND \"resourceId\" = $2",
        )
        .bind(&client_id)
        .bind(RESOURCE)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(link.get::<i64, _>("n"), 1);

        // Public client: no secret anywhere.
        let (status, body, _) = register(
            &client,
            &base,
            json!({
                "redirect_uris": ["https://app.example.test/cb"],
                "token_endpoint_auth_method": "none",
            }),
        )
        .await;
        assert_eq!(status, 201, "body: {body}");
        assert!(body.get("client_secret").is_none());
        assert!(body.get("client_secret_expires_at").is_none());
        let stored: Option<String> = sqlx::query(
            "SELECT \"clientSecret\" AS secret FROM \"oauthClient\" WHERE \"clientId\" = $1",
        )
        .bind(body["client_id"].as_str().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("secret");
        assert_eq!(stored, None);
    })
    .await;
}

#[tokio::test]
async fn registration_authenticated_names_owner() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let email = format!("owner-{}@example.test", nonce());
        let res = client
            .post(format!("{base}/api/auth/sign-up/email"))
            .json(&json!({"email": email, "password": "correct horse battery", "name": "Owner"}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let signup: Value = res.json().await.unwrap();
        let token = signup["token"].as_str().unwrap().to_string();
        let user_id = signup["user"]["id"].as_str().unwrap().to_string();

        let res = client
            .post(format!("{base}/api/auth/oauth2/register"))
            .header("cookie", format!("better-auth.session_token={token}"))
            .json(&json!({"redirect_uris": ["https://app.example.test/cb"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 201);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["user_id"], user_id);
        let stored: Option<String> = sqlx::query(
            "SELECT \"userId\" AS owner FROM \"oauthClient\" WHERE \"clientId\" = $1",
        )
        .bind(body["client_id"].as_str().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("owner");
        assert_eq!(stored.as_deref(), Some(user_id.as_str()));
    })
    .await;
}

#[tokio::test]
async fn registration_rejection_texts_part_one() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let https = json!({"redirect_uris": ["https://app.example.test/cb"]});

        // R1: forbidden fields, no description.
        let mut body = https.clone();
        body["jwks_uri"] = json!("https://app.example.test/jwks.json");
        assert_oauth_error(
            &register(&client, &base, body).await,
            400,
            "invalid_client_metadata",
            None,
        );
        // R2: a Bearer token this deployment does not validate.
        let res = client
            .post(format!("{base}/api/auth/oauth2/register"))
            .header("authorization", "Bearer some-token")
            .json(&https)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401);
        assert_eq!(
            res.headers()
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer error=\"invalid_token\"")
        );
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"], "invalid_token");
        assert_eq!(body["error_description"], "Invalid initial access token");
        // R2 malformed: scheme words without credentials.
        let res = client
            .post(format!("{base}/api/auth/oauth2/register"))
            .header("authorization", "Bearer")
            .json(&https)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"], "invalid_request");
        assert_eq!(
            body["error_description"],
            "Malformed initial access token Authorization header"
        );
        // R3/R4: wrong types and blanks.
        assert_oauth_error(
            &register(&client, &base, json!({"redirect_uris": "https://x.example/cb"})).await,
            400,
            "invalid_redirect_uri",
            Some("redirect_uris must be a array"),
        );
        let mut body = https.clone();
        body["client_name"] = json!("   ");
        assert_oauth_error(
            &register(&client, &base, body).await,
            400,
            "invalid_client_metadata",
            Some("client_name: client_name cannot be empty"),
        );
        let mut body = https.clone();
        body["application_type"] = json!("ios");
        assert_oauth_error(
            &register(&client, &base, body).await,
            400,
            "invalid_client_metadata",
            Some("application_type must be one of: web, native"),
        );
        let mut body = https.clone();
        body["skip_consent"] = json!(true);
        assert_oauth_error(
            &register(&client, &base, body).await,
            400,
            "invalid_client_metadata",
            Some("skip_consent: skip_consent cannot be set during dynamic client registration"),
        );
        // R5: no mutually supported grant.
        assert_oauth_error(
            &register(&client, &base, json!({"grant_types": ["client_credentials"]})).await,
            400,
            "invalid_client_metadata",
            Some("no mutually supported grant_type among client_credentials"),
        );
    })
    .await;
}

#[tokio::test]
async fn registration_rejection_texts_part_two() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let https = json!({"redirect_uris": ["https://app.example.test/cb"]});

        let mut body = https.clone();
        body["token_endpoint_auth_method"] = json!("client_secret_jwt");
        assert_oauth_error(
            &register(&client, &base, body).await,
            400,
            "invalid_client_metadata",
            Some("unsupported token_endpoint_auth_method client_secret_jwt"),
        );
        assert_oauth_error(
            &register(&client, &base, json!({})).await,
            400,
            "invalid_redirect_uri",
            Some("Redirect URIs are required for authorization_code and implicit grant types"),
        );
        assert_oauth_error(
            &register(&client, &base, json!({"redirect_uris": ["http://example.com/cb"]})).await,
            400,
            "invalid_redirect_uri",
            Some("web clients require https redirect URIs on non-loopback hosts: http://example.com/cb"),
        );
        let mut body = https.clone();
        body["post_logout_redirect_uris"] = json!(["http://example.com/out"]);
        assert_oauth_error(
            &register(&client, &base, body).await,
            400,
            "invalid_redirect_uri",
            Some("Redirect URI must use HTTPS (HTTP allowed only for loopback hosts): http://example.com/out"),
        );
        let mut body = https.clone();
        body["subject_type"] = json!("pairwise");
        assert_oauth_error(
            &register(&client, &base, body).await,
            400,
            "invalid_client_metadata",
            Some("pairwise subject_type requires server pairwiseSecret configuration"),
        );
        let mut body = https.clone();
        body["scope"] = json!("admin");
        assert_oauth_error(
            &register(&client, &base, body).await,
            400,
            "invalid_scope",
            Some("cannot request scope admin"),
        );
        let mut body = https.clone();
        body["token_endpoint_auth_method"] = json!("private_key_jwt");
        assert_oauth_error(
            &register(&client, &base, body).await,
            400,
            "invalid_client_metadata",
            Some("private_key_jwt requires either jwks or jwks_uri"),
        );
        let mut body = https.clone();
        body["resources"] = json!(["https://other.example/api"]);
        assert_oauth_error(
            &register(&client, &base, body).await,
            400,
            "invalid_target",
            Some("requested resource https://other.example/api is not allowed for client registration"),
        );
    })
    .await;
}

#[tokio::test]
async fn application_type_inference() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let cases: Vec<(Value, &str)> = vec![
            (json!({"redirect_uris": ["http://localhost:3000/cb"]}), "native"),
            (json!({"redirect_uris": ["https://app.example.test/cb"]}), "web"),
            (json!({"redirect_uris": ["myapp://cb/path"]}), "native"),
            (
                json!({"redirect_uris": ["https://app.example.test/cb", "http://127.0.0.1/cb"]}),
                "native",
            ),
        ];
        for (body, expected) in cases {
            let (status, body, _) = register(&client, &base, body).await;
            assert_eq!(status, 201, "body: {body}");
            assert_eq!(body["application_type"], expected, "body: {body}");
            let stored: Option<String> = sqlx::query(
                "SELECT \"applicationType\" AS kind FROM \"oauthClient\" WHERE \"clientId\" = $1",
            )
            .bind(body["client_id"].as_str().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap()
            .get("kind");
            assert_eq!(stored.as_deref(), Some(expected));
        }
    })
    .await;
}

#[tokio::test]
async fn discovery_documents_and_consent_block() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();

        // P1/P2.
        let res = client
            .get(format!("{base}/.well-known/oauth-authorization-server"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(
            res.headers()
                .get("cache-control")
                .and_then(|value| value.to_str().ok()),
            Some("public, max-age=15, stale-while-revalidate=15, stale-if-error=86400")
        );
        let doc: Value = res.json().await.unwrap();
        let algs = json!(["RS256", "RS384", "RS512", "PS256", "PS384", "PS512", "ES256", "ES384", "EdDSA"]);
        let confidential = json!(["client_secret_basic", "client_secret_post", "private_key_jwt"]);
        assert_eq!(
            doc,
            json!({
                "client_id_metadata_document_supported": true,
                "scopes_supported": ["mcp:use", "offline_access"],
                "issuer": "https://auth.example.test",
                "authorization_endpoint": "https://auth.example.test/api/auth/oauth2/authorize",
                "token_endpoint": "https://auth.example.test/api/auth/oauth2/token",
                "jwks_uri": "https://auth.example.test/api/auth/jwks",
                "registration_endpoint": "https://auth.example.test/api/auth/oauth2/register",
                "introspection_endpoint": "https://auth.example.test/api/auth/oauth2/introspect",
                "revocation_endpoint": "https://auth.example.test/api/auth/oauth2/revoke",
                "response_types_supported": ["code"],
                "response_modes_supported": ["query"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "token_endpoint_auth_methods_supported": ["none", "client_secret_basic", "client_secret_post", "private_key_jwt"],
                "token_endpoint_auth_signing_alg_values_supported": algs,
                "introspection_endpoint_auth_methods_supported": confidential,
                "introspection_endpoint_auth_signing_alg_values_supported": algs,
                "revocation_endpoint_auth_methods_supported": confidential,
                "revocation_endpoint_auth_signing_alg_values_supported": algs,
                "code_challenge_methods_supported": ["S256"],
                "authorization_response_iss_parameter_supported": true,
                "dpop_signing_alg_values_supported": ["EdDSA", "ES256", "PS256", "RS256"],
                "backchannel_logout_supported": true,
                "backchannel_logout_session_supported": true,
            })
        );

        // P3 at both paths; POST answers 405 with Allow.
        let expected_prm = json!({
            "resource": RESOURCE,
            "authorization_servers": ["https://auth.example.test"],
            "bearer_methods_supported": ["header"],
            "dpop_signing_alg_values_supported": ["EdDSA", "ES256", "PS256", "RS256"],
            "scopes_supported": ["mcp:use"],
        });
        for path in [
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-protected-resource/api/mcp",
        ] {
            let res = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(res.status(), 200, "{path}");
            assert_eq!(res.json::<Value>().await.unwrap(), expected_prm, "{path}");
        }
        let res = client
            .post(format!("{base}/.well-known/oauth-protected-resource"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 405);
        assert_eq!(
            res.headers().get("allow").and_then(|value| value.to_str().ok()),
            Some("GET, HEAD")
        );

        // K2: consent stays blocked over HTTP.
        let res = client
            .post(format!("{base}/api/auth/oauth2/consent"))
            .json(&json!({"accept": true, "oauth_query": "x"}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 404);
        assert_eq!(
            res.json::<Value>().await.unwrap(),
            json!({"error": "Not available in version 1"})
        );
    })
    .await;
}

fn minimal_client(client_id: &str, created_at: chrono::DateTime<chrono::Utc>) -> rakazo_db::mcp_oauth_clients::NewOAuthClient {
    rakazo_db::mcp_oauth_clients::NewOAuthClient {
        client_id: client_id.to_string(),
        client_secret: None,
        client_discovery_id: None,
        subject_type: None,
        scopes: vec!["mcp:use".to_string(), "offline_access".to_string()],
        user_id: None,
        created_at,
        updated_at: created_at,
        name: None,
        uri: None,
        icon: None,
        contacts: vec![],
        tos: None,
        policy: None,
        software_id: None,
        software_version: None,
        software_statement: None,
        redirect_uris: vec!["https://app.example.test/cb".to_string()],
        post_logout_redirect_uris: vec![],
        backchannel_logout_uri: None,
        backchannel_logout_session_required: None,
        token_endpoint_auth_method: Some("none".to_string()),
        application_type: Some("web".to_string()),
        jwks: None,
        jwks_uri: None,
        grant_types: vec!["authorization_code".to_string()],
        response_types: vec!["code".to_string()],
        dpop_bound_access_tokens: Some(false),
    }
}

#[tokio::test]
async fn prune_deletes_only_abandoned() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        let now = chrono::Utc::now();
        let old = now - chrono::Duration::days(31);
        for i in 0..101 {
            rakazo_db::mcp_oauth_clients::insert_client_with_link(
                &pool,
                &minimal_client(&format!("old-{i:03}"), old),
                None,
            )
            .await
            .unwrap();
        }
        // Keepers: discovered, consented, owned, recent.
        rakazo_db::mcp_oauth_clients::insert_client_with_link(
            &pool,
            &minimal_client("keep-discovery", old),
            None,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE \"oauthClient\" SET \"clientDiscoveryId\" = 'https://x.example/meta' WHERE \"clientId\" = 'keep-discovery'")
            .execute(&pool)
            .await
            .unwrap();
        rakazo_db::mcp_oauth_clients::insert_client_with_link(
            &pool,
            &minimal_client("keep-consent", old),
            None,
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO \"oauthConsent\" (id, \"clientId\", resources, scopes, \"createdAt\", \"updatedAt\") \
             VALUES ('consent-1', 'keep-consent', $1, $2, statement_timestamp(), statement_timestamp())",
        )
        .bind(vec![RESOURCE.to_string()])
        .bind(vec!["mcp:use".to_string()])
        .execute(&pool)
        .await
        .unwrap();
        rakazo_db::mcp_oauth_clients::insert_client_with_link(
            &pool,
            &minimal_client("keep-recent", now),
            None,
        )
        .await
        .unwrap();

        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let (status, body, _) = register(
            &client,
            &base,
            json!({"redirect_uris": ["https://app.example.test/cb"]}),
        )
        .await;
        assert_eq!(status, 201, "body: {body}");

        let remaining_old: i64 = sqlx::query(
            "SELECT COUNT(*) AS n FROM \"oauthClient\" WHERE \"clientId\" LIKE 'old-%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("n");
        assert_eq!(remaining_old, 1, "100 of 101 pruned");
        for keeper in ["keep-discovery", "keep-consent", "keep-recent"] {
            let found = rakazo_db::mcp_oauth_clients::find_client(&pool, keeper)
                .await
                .unwrap();
            assert!(found.is_some(), "{keeper} stays");
        }
    })
    .await;
}

#[tokio::test]
async fn failed_link_insert_leaves_no_client() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        let result = rakazo_db::mcp_oauth_clients::insert_client_with_link(
            &pool,
            &minimal_client("orphan-link", chrono::Utc::now()),
            Some("https://missing.example/api/mcp"),
        )
        .await;
        assert!(result.is_err());
        let found = rakazo_db::mcp_oauth_clients::find_client(&pool, "orphan-link")
            .await
            .unwrap();
        assert!(found.is_none());
    })
    .await;
}

#[tokio::test]
async fn disabled_resource_is_never_reseeded() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let (status, _, _) = register(
            &client,
            &base,
            json!({"redirect_uris": ["https://app.example.test/cb"]}),
        )
        .await;
        assert_eq!(status, 201);
        sqlx::query("UPDATE \"oauthResource\" SET disabled = true WHERE identifier = $1")
            .bind(RESOURCE)
            .execute(&pool)
            .await
            .unwrap();

        // A fresh McpOAuth (the restart) must not clear the disable.
        let mcp = rakazo_api::mcp_oauth::McpOAuth::from_process(pool.clone(), AUTH_BASE)
            .expect("feature resolves");
        drop(mcp);
        let (status, body, _) = register(
            &client,
            &base,
            json!({"redirect_uris": ["https://app.example.test/cb"]}),
        )
        .await;
        assert_eq!(status, 400, "body: {body}");
        assert_eq!(body["error"], "invalid_target");
        assert_eq!(
            body["error_description"],
            format!("requested resource {RESOURCE} is disabled")
        );
        let count: i64 = sqlx::query("SELECT COUNT(*) AS n FROM \"oauthResource\" WHERE identifier = $1")
            .bind(RESOURCE)
            .fetch_one(&pool)
            .await
            .unwrap()
            .get("n");
        assert_eq!(count, 1);
    })
    .await;
}

#[tokio::test]
async fn register_limit_counts_per_caller() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool| async move {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let mut last_status = 0u16;
        for _ in 0..16 {
            let (status, _, _) = register(&client, &base, json!({})).await;
            last_status = status;
        }
        assert_eq!(last_status, 429, "16th registration in the window is limited");
    })
    .await;
}

#[tokio::test]
async fn insecure_web_origin_keeps_feature_off() {
    unsafe { set_env(&[("WEB_ORIGIN", "http://web.example.test")]) };
    pg_test_schema::with_schema(|pool: PgPool| async move {
        let mcp = rakazo_api::mcp_oauth::McpOAuth::from_process(pool.clone(), AUTH_BASE);
        assert!(mcp.is_none(), "plain http off-loopback disables the feature");
        let router = rakazo_api::mcp_oauth::metadata_router(None);
        let res = router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/.well-known/oauth-authorization-server")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), 404);
    })
    .await;
    unsafe { set_env(BASE_ENV) };
}

use tower::ServiceExt as _;
