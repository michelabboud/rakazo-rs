//! CON-31 gated PG proof: Client ID Metadata Document lookup
//! against the shared schema with a fake fetcher — routing (U1–U4),
//! first save and refresh clearing (D2/D3), conditional refetch and
//! joining (F2/F6), pacing (F4/F5), failure texts (F1/F2), and the
//! insert-collision outcomes (D4).

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_api::mcp_oauth::client_document_fetch::{
    DocumentFetcher, DocumentResponse, FetchProblem,
};
use rakazo_api::mcp_oauth::client_lookup::ClientLookup;
use rakazo_api::mcp_oauth::McpOAuth;
use rakazo_db::mcp_oauth_clients::{NewOAuthClient, OAuthClientRow};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "test-secret-for-pg-tests-only-0123456789";
const ID: &str = "https://id.example/meta";
const ID2: &str = "https://id-two.example/meta";

const BASE_ENV: &[(&str, &str)] = &[
    ("BETTER_AUTH_SECRET", SECRET),
    ("WEB_ORIGIN", "https://web.example.test"),
];

/// SAFETY: gated tests own the process env and run one at a time.
unsafe fn set_env(vars: &[(&str, &str)]) {
    for (key, value) in vars {
        unsafe { std::env::set_var(key, value) };
    }
}

type Responder = Arc<
    dyn Fn(&str, &[(String, String)]) -> Result<DocumentResponse, FetchProblem>
        + Send
        + Sync,
>;

type RecordedCalls = Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>;

struct FakeFetcher {
    responder: Responder,
    delay_ms: u64,
    calls: RecordedCalls,
}

impl FakeFetcher {
    fn new(responder: Responder) -> Arc<Self> {
        Arc::new(Self {
            responder,
            delay_ms: 0,
            calls: Arc::new(Mutex::new(vec![])),
        })
    }

    fn with_delay(self: &Arc<Self>, delay_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            responder: Arc::clone(&self.responder),
            delay_ms,
            calls: Arc::clone(&self.calls),
        })
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn call_headers(&self, index: usize) -> Vec<(String, String)> {
        self.calls.lock().unwrap()[index].1.clone()
    }
}

impl DocumentFetcher for FakeFetcher {
    fn get<'a>(
        &'a self,
        url: &'a str,
        headers: &'a [(String, String)],
        _max_bytes: usize,
    ) -> Pin<Box<dyn Future<Output = Result<DocumentResponse, FetchProblem>> + Send + 'a>> {
        let url = url.to_string();
        let recorded: Vec<(String, String)> = headers.to_vec();
        self.calls.lock().unwrap().push((url.clone(), recorded));
        let responder = Arc::clone(&self.responder);
        let delay = self.delay_ms;
        Box::pin(async move {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            responder(&url, headers)
        })
    }
}

fn document_response(status: u16, headers: &[(&str, &str)], body: Value) -> DocumentResponse {
    DocumentResponse {
        status,
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        body: body.to_string().into_bytes(),
        truncated: false,
    }
}

fn raw_response(status: u16, headers: &[(&str, &str)], body: &[u8]) -> DocumentResponse {
    DocumentResponse {
        status,
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        body: body.to_vec(),
        truncated: false,
    }
}

fn doc(client_id: &str) -> Value {
    json!({
        "client_id": client_id,
        "client_name": "Doc Client",
        "redirect_uris": ["https://app.example.test/cb"],
        "grant_types": ["authorization_code", "urn:custom:grant"],
    })
}

fn mcp_with(pool: PgPool, fetcher: Arc<FakeFetcher>) -> Arc<McpOAuth> {
    McpOAuth::from_process_with_fetcher(
        pool,
        "https://auth.example.test",
        fetcher as Arc<dyn DocumentFetcher>,
    )
    .expect("feature resolves")
}

fn minimal_row(client_id: &str, discovery: Option<&str>) -> NewOAuthClient {
    let now = chrono::Utc::now();
    NewOAuthClient {
        client_id: client_id.to_string(),
        client_secret: None,
        client_discovery_id: discovery.map(str::to_string),
        subject_type: None,
        scopes: vec!["mcp:use".to_string(), "offline_access".to_string()],
        user_id: None,
        created_at: now,
        updated_at: now,
        name: Some("Static".to_string()),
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
        application_type: None,
        jwks: None,
        jwks_uri: None,
        grant_types: vec!["authorization_code".to_string()],
        response_types: vec!["code".to_string()],
        dpop_bound_access_tokens: Some(false),
    }
}

fn found(result: Result<ClientLookup, rakazo_api::mcp_oauth::error::OAuthFailure>) -> OAuthClientRow {
    match result.expect("lookup resolves") {
        ClientLookup::Found(row) => *row,
        ClientLookup::Missing => panic!("expected a found client"),
    }
}

#[tokio::test]
async fn routing_rules() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool: PgPool| async move {
        let fetcher = FakeFetcher::new(Arc::new(|_, _| {
            Ok(document_response(
                200,
                &[("content-type", "application/json"), ("cache-control", "max-age=3600")],
                doc(ID),
            ))
        }));
        let mcp = mcp_with(pool.clone(), fetcher.clone());

        // U1/U4: not document-shaped ids are simply absent.
        for id in ["", "not a url", "http://id.example/meta", "plain-id"] {
            assert!(
                matches!(mcp.client(id).await.unwrap(), ClientLookup::Missing),
                "id: {id}"
            );
        }

        // U2: a non-discovery row answers as-is, no fetch.
        rakazo_db::mcp_oauth_clients::insert_client_with_link(
            &pool,
            &minimal_row(ID, None),
            None,
        )
        .await
        .unwrap();
        let row = found(mcp.client(ID).await);
        assert_eq!(row.name.as_deref(), Some("Static"));
        assert_eq!(fetcher.call_count(), 0);

        // U3: another discovery source's row is not ours.
        rakazo_db::mcp_oauth_clients::insert_client_with_link(
            &pool,
            &minimal_row(ID2, Some("other")),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(mcp.client(ID2).await.unwrap(), ClientLookup::Missing));
        assert_eq!(fetcher.call_count(), 0);

        // U3: a cimd row under a non-URL id never matches.
        rakazo_db::mcp_oauth_clients::insert_client_with_link(
            &pool,
            &minimal_row("plain-cimd-id", Some("cimd")),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            mcp.client("plain-cimd-id").await.unwrap(),
            ClientLookup::Missing
        ));
    })
    .await;
}

#[tokio::test]
async fn first_use_saves_document_unsanitised_grants() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool: PgPool| async move {
        let fetcher = FakeFetcher::new(Arc::new(|_, _| {
            Ok(document_response(
                200,
                &[("content-type", "application/json"), ("cache-control", "max-age=3600")],
                doc(ID),
            ))
        }));
        let mcp = mcp_with(pool.clone(), fetcher.clone());

        let row = found(mcp.client(ID).await);
        assert_eq!(row.client_id, ID);
        assert_eq!(row.client_discovery_id.as_deref(), Some("cimd"));
        assert_eq!(row.name.as_deref(), Some("Doc Client"));
        assert_eq!(
            row.scopes,
            vec!["mcp:use".to_string(), "offline_access".to_string()]
        );
        // Grants are stored as sent, not filtered (D2 trap).
        assert_eq!(
            row.grant_types,
            vec!["authorization_code".to_string(), "urn:custom:grant".to_string()]
        );
        assert_eq!(row.response_types, vec!["code".to_string()]);
        assert_eq!(row.application_type, None);
        assert_eq!(row.token_endpoint_auth_method.as_deref(), Some("none"));
        assert_eq!(row.client_secret, None);
        assert_eq!(row.user_id, None);
        assert_eq!(row.disabled, Some(false));
        assert_eq!(fetcher.call_count(), 1);

        let count: i64 = sqlx::query(
            "SELECT COUNT(*) AS n FROM \"oauthClientResource\" WHERE \"clientId\" = $1",
        )
        .bind(ID)
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("n");
        assert_eq!(count, 1);

        // Fresh entry + saved row: the second look never fetches.
        let again = found(mcp.client(ID).await);
        assert_eq!(again.id, row.id);
        assert_eq!(fetcher.call_count(), 1);
    })
    .await;
}

#[tokio::test]
async fn stale_entry_refetch_conditional_and_refresh_clears() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool: PgPool| async move {
        let state = Arc::new(Mutex::new(0usize));
        let responder: Responder = {
            let state = Arc::clone(&state);
            Arc::new(move |_url, headers| {
                let mut turn = state.lock().unwrap();
                *turn += 1;
                if *turn == 1 {
                    Ok(document_response(
                        200,
                        &[
                            ("content-type", "application/json"),
                            ("cache-control", "max-age=0"),
                            ("etag", "\"v1\""),
                        ],
                        json!({
                            "client_id": ID,
                            "client_name": "Old",
                            "contacts": ["a@example.test"],
                            "software_id": "sw-1",
                            "subject_type": "public",
                            "redirect_uris": ["https://app.example.test/cb"],
                            "grant_types": ["authorization_code"],
                        }),
                    ))
                } else if *turn == 2
                    && headers
                        .iter()
                        .any(|(name, value)| name == "if-none-match" && value == "\"v1\"")
                {
                    Ok(raw_response(
                        304,
                        &[("cache-control", "max-age=0"), ("etag", "\"v1\"")],
                        b"",
                    ))
                } else {
                    Ok(document_response(
                        200,
                        &[
                            ("content-type", "application/json"),
                            ("cache-control", "max-age=0"),
                            ("etag", "\"v2\""),
                        ],
                        json!({
                            "client_id": ID,
                            "client_name": "New",
                            "redirect_uris": ["https://app.example.test/cb"],
                            "grant_types": ["refresh_token"],
                        }),
                    ))
                }
            })
        };
        let fetcher = FakeFetcher::new(responder);
        let mcp = mcp_with(pool.clone(), fetcher.clone());

        let row = found(mcp.client(ID).await);
        assert_eq!(row.name.as_deref(), Some("Old"));
        assert_eq!(row.contacts, vec!["a@example.test".to_string()]);

        // Operator switches the client off; a refresh must keep it.
        sqlx::query("UPDATE \"oauthClient\" SET disabled = true, \"subjectType\" = 'public' WHERE \"clientId\" = $1")
            .bind(ID)
            .execute(&pool)
            .await
            .unwrap();

        // Second look: stale entry goes conditional; the fake's
        // first conditional answer (304) keeps the old document, so
        // force one more expiry by answering 200 next: emulate by
        // clearing the cached freshness through a third look after
        // the 304 refreshed max-age=0 (still stale).
        let row = found(mcp.client(ID).await);
        assert_eq!(row.name.as_deref(), Some("Old"));
        let second_headers = fetcher.call_headers(1);
        assert!(
            second_headers
                .iter()
                .any(|(name, value)| name == "if-none-match" && value == "\"v1\""),
            "conditional sent: {second_headers:?}"
        );

        // Third look fetches v2: omitted fields clear, operator
        // columns survive, subject_type (not cleared) survives the
        // document omitting it.
        let row = found(mcp.client(ID).await);
        assert_eq!(row.name.as_deref(), Some("New"));
        assert_eq!(row.contacts, Vec::<String>::new());
        assert_eq!(row.software_id, None);
        assert_eq!(row.response_types, Vec::<String>::new());
        assert_eq!(row.grant_types, vec!["refresh_token".to_string()]);
        assert_eq!(row.disabled, Some(true));
        assert_eq!(row.subject_type.as_deref(), Some("public"));
    })
    .await;
}

#[tokio::test]
async fn fetch_failure_texts_and_pacing() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool: PgPool| async move {
        let responder: Responder = Arc::new(|url: &str, _headers| {
            if url.contains("status404") {
                Ok(raw_response(404, &[], b"nope"))
            } else if url.contains("plaintext") {
                Ok(raw_response(
                    200,
                    &[("content-type", "text/plain")],
                    b"{}",
                ))
            } else if url.contains("toolarge-cl") {
                Ok(raw_response(
                    200,
                    &[("content-type", "application/json"), ("content-length", "99999")],
                    b"{}",
                ))
            } else if url.contains("toolarge-body") {
                let mut body = vec![b'a'; 5121];
                body[0] = b'{';
                Ok(raw_response(
                    200,
                    &[("content-type", "application/json")],
                    &body,
                ))
            } else if url.contains("badjson") {
                Ok(raw_response(
                    200,
                    &[("content-type", "application/json")],
                    b"{nope",
                ))
            } else if url.contains("mismatch") {
                Ok(document_response(
                    200,
                    &[("content-type", "application/json")],
                    {
                        let mut value = doc(ID);
                        value["client_id"] = json!("https://id.example/other");
                        value
                    },
                ))
            } else if url.contains("timeout") {
                Err(FetchProblem::TimedOut)
            } else {
                Err(FetchProblem::Failed)
            }
        });
        let fetcher = FakeFetcher::new(responder);
        let mcp = mcp_with(pool.clone(), fetcher.clone());

        let cases: Vec<(&str, &str)> = vec![
            (
                "https://status404.example/meta",
                "Metadata document fetch returned HTTP 404",
            ),
            (
                "https://plaintext.example/meta",
                "Metadata document has unacceptable Content-Type \"text/plain\": \
                 expected application/json (RFC 8414 §3.1)",
            ),
            (
                "https://toolarge-cl.example/meta",
                "Metadata document exceeds the 5120-byte limit",
            ),
            (
                "https://toolarge-body.example/meta",
                "Metadata document exceeds the 5120-byte limit",
            ),
            (
                "https://badjson.example/meta",
                "Metadata document is not valid JSON",
            ),
            (
                "https://mismatch.example/meta",
                "client_id \"https://id.example/other\" does not match the metadata \
                 document URL",
            ),
            (
                "https://timeout.example/meta",
                "Metadata document fetch timed out",
            ),
        ];
        for (id, expected) in cases {
            let failure = mcp.client(id).await.err().expect("fails");
            assert_eq!(failure.status, 400, "id: {id}");
            assert_eq!(failure.error, "invalid_client", "id: {id}");
            assert_eq!(failure.description.as_deref(), Some(expected), "id: {id}");
        }

        // F5: an immediate retry sits inside the per-client minimum
        // interval and is refused without another fetch.
        let before = fetcher.call_count();
        let failure = mcp.client("https://status404.example/meta").await.err().unwrap();
        assert_eq!(failure.status, 429);
        assert_eq!(failure.error, "temporarily_unavailable");
        assert_eq!(
            failure.description.as_deref(),
            Some("metadata document fetch is within the per-client minimum interval")
        );
        assert_eq!(fetcher.call_count(), before);
    })
    .await;
}

#[tokio::test]
async fn busy_restores_the_minimum_interval_mark() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool: PgPool| async move {
        let state = Arc::new(Mutex::new(0usize));
        let responder: Responder = {
            let state = Arc::clone(&state);
            Arc::new(move |_url, _headers| {
                let mut turn = state.lock().unwrap();
                *turn += 1;
                if *turn == 1 {
                    Err(FetchProblem::Busy)
                } else {
                    Ok(document_response(
                        200,
                        &[("content-type", "application/json"), ("cache-control", "max-age=3600")],
                        doc(ID),
                    ))
                }
            })
        };
        let fetcher = FakeFetcher::new(responder);
        let mcp = mcp_with(pool.clone(), fetcher.clone());

        let failure = mcp.client(ID).await.err().expect("busy");
        assert_eq!(failure.status, 429);
        assert_eq!(failure.description.as_deref(), Some("metadata DNS lookup capacity exceeded"));

        // No interval refusal: the retry fetches at once.
        let row = found(mcp.client(ID).await);
        assert_eq!(row.client_id, ID);
        assert_eq!(fetcher.call_count(), 2);
    })
    .await;
}

#[tokio::test]
async fn concurrent_lookups_join_one_fetch() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool: PgPool| async move {
        let fetcher = FakeFetcher::new(Arc::new(|_, _| {
            Ok(document_response(
                200,
                &[("content-type", "application/json"), ("cache-control", "max-age=3600")],
                doc(ID),
            ))
        }))
        .with_delay(300);
        let mcp = mcp_with(pool.clone(), fetcher.clone());

        let first = mcp.clone();
        let second = mcp.clone();
        let (a, b) = tokio::join!(
            async move { first.client(ID).await },
            async move { second.client(ID).await },
        );
        assert!(found(a).client_id == ID);
        assert!(found(b).client_id == ID);
        assert_eq!(fetcher.call_count(), 1);
    })
    .await;
}

#[tokio::test]
async fn insert_collision_outcomes() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool: PgPool| async move {
        // Another discovery source wins the insert race.
        let slow = FakeFetcher::new(Arc::new(|_, _| {
            Ok(document_response(
                200,
                &[("content-type", "application/json"), ("cache-control", "max-age=3600")],
                doc(ID),
            ))
        }))
        .with_delay(400);
        let mcp = mcp_with(pool.clone(), slow);
        let racing = mcp.clone();
        let task = tokio::spawn(async move { racing.client(ID).await });
        tokio::time::sleep(Duration::from_millis(120)).await;
        rakazo_db::mcp_oauth_clients::insert_client_with_link(
            &pool,
            &minimal_row(ID, Some("other")),
            None,
        )
        .await
        .unwrap();
        let failure = task.await.unwrap().err().expect("collision refused");
        assert_eq!(failure.status, 400);
        assert_eq!(failure.error, "invalid_client");
        assert_eq!(
            failure.description.as_deref(),
            Some("client_id is already owned by a different registration source")
        );

        // A cimd row winning the race is refreshed through, one row.
        let slow2 = FakeFetcher::new(Arc::new(|_, _| {
            Ok(document_response(
                200,
                &[("content-type", "application/json"), ("cache-control", "max-age=3600")],
                doc(ID2),
            ))
        }))
        .with_delay(400);
        let mcp2 = mcp_with(pool.clone(), slow2);
        let racing2 = mcp2.clone();
        let task = tokio::spawn(async move { racing2.client(ID2).await });
        tokio::time::sleep(Duration::from_millis(120)).await;
        rakazo_db::mcp_oauth_clients::insert_client_with_link(
            &pool,
            &minimal_row(ID2, Some("cimd")),
            None,
        )
        .await
        .unwrap();
        let row = found(task.await.unwrap());
        assert_eq!(row.name.as_deref(), Some("Doc Client"));
        let count: i64 = sqlx::query(
            "SELECT COUNT(*) AS n FROM \"oauthClient\" WHERE \"clientId\" = $1",
        )
        .bind(ID2)
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("n");
        assert_eq!(count, 1);
    })
    .await;
}

#[tokio::test]
async fn uncacheable_document_refetches_each_time() {
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(|pool: PgPool| async move {
        let fetcher = FakeFetcher::new(Arc::new(|_, _| {
            Ok(document_response(
                200,
                &[("content-type", "application/json"), ("cache-control", "no-store")],
                doc(ID),
            ))
        }));
        let mcp = mcp_with(pool.clone(), fetcher.clone());
        let first = found(mcp.client(ID).await);
        let second = found(mcp.client(ID).await);
        assert_eq!(first.id, second.id);
        assert_eq!(fetcher.call_count(), 2);
    })
    .await;
}
