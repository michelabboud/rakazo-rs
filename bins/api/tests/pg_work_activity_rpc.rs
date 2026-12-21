//! MSG-23 acceptance (api side): `followWorkActivity` and
//! `registerWorkActivityStarts` with the feature off and on
//! (W1–W7, limits, another person's token, the sixth card).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rakazo_api::auth_guard::ActorContext;
use rakazo_api::rpc_work_activity_pg::{PgWorkActivityStore, router_with_store};
use rakazo_contracts::ids::Actor;
use rakazo_db::PgJobQueue;
use rakazo_db::push_registrations::token_digest;
use rakazo_db::work_activity::{load_cards, load_starts, open_card_token, open_start_token};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

const KEY: &str = "test-encryption-key-for-work-activity-01";

async fn connect() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
    PgJobQueue::new(pool.clone())
        .migrate()
        .await
        .expect("jobs schema");
    pool
}

fn uniq(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0)
    )
}

fn hex_token(tag: &str) -> String {
    token_digest(tag).repeat(2)[..64].to_owned()
}

fn actor_ctx(user: &str, session: Option<&str>) -> ActorContext {
    ActorContext {
        actor: Actor {
            user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
            space_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
            email: format!("{user}@example.test"),
            is_deployment_owner: false,
        },
        session_id: session.map(str::to_owned),
        space_paused: Some(false),
        user_labs: Vec::new(),
        browser_session_cookie: None,
        native_session_id: None,
    }
}

async fn post(
    store: &Arc<PgWorkActivityStore>,
    actor: ActorContext,
    procedure: &str,
    input: Value,
) -> (StatusCode, Value) {
    let app = router_with_store(Arc::clone(store), None).layer(axum::Extension(actor));
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/rpc/notifications/{procedure}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "json": input })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn seed_user(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, timezone, "updatedAt")
           VALUES ($1,'User',$2,'UTC',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(format!("{id}@example.test"))
    .execute(pool)
    .await
    .expect("user");
}

async fn seed_work(pool: &PgPool, tag: &str) -> (String, String, String) {
    let run_tag = uniq(tag);
    let user = format!("user_{run_tag}");
    let space = format!("space_{run_tag}");
    let bot = format!("bot_{run_tag}");
    let thread = format!("t_{run_tag}");
    let run = format!("r_{run_tag}");
    let session = format!("sess_{run_tag}");
    seed_user(pool, &user).await;
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1,$1,'Org',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("org-{space}"))
    .execute(pool)
    .await
    .expect("org");
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
           VALUES ($1,$2,'Space',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .bind(format!("org-{space}"))
    .execute(pool)
    .await
    .expect("space");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,'Helper','blue','shared',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .execute(pool)
    .await
    .expect("bot");
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
           VALUES ($1,$2,$3,$4,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&thread)
    .bind(&space)
    .bind(&user)
    .bind(&bot)
    .execute(pool)
    .await
    .expect("thread");
    sqlx::query(
        r#"INSERT INTO rakazo_runs
             (run_id, bot_id, thread_id, prompt, status, trigger, space_id, user_id, created_at, updated_at)
           VALUES ($1,$2,$3,'go','running','user',$4,$5,now(),now()) ON CONFLICT (run_id) DO NOTHING"#,
    )
    .bind(&run)
    .bind(&bot)
    .bind(&thread)
    .bind(&space)
    .bind(&user)
    .execute(pool)
    .await
    .expect("run");
    sqlx::query(
        r#"INSERT INTO "session" (id, "userId", token, "expiresAt", "updatedAt")
           VALUES ($1,$2,$3, now() + interval '24 hours', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&session)
    .bind(&user)
    .bind(format!("tok-{session}"))
    .execute(pool)
    .await
    .expect("session");
    (user, session, run_tag)
}

fn following(body: &Value) -> Option<bool> {
    body.get("json")
        .and_then(|json| json.get("following"))
        .and_then(Value::as_bool)
}

/// Acceptance 13 (W1, W6 feature-off): without support the
/// check answers false, a token stores nothing, starts
/// answer ok and store nothing; session and token shape are
/// still enforced.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn feature_off_answers_and_stores_nothing() {
    let pool = connect().await;
    let (user, session, _tag) = seed_work(&pool, "off").await;
    let store = Arc::new(PgWorkActivityStore::with_parts(
        pool.clone(),
        KEY.to_owned(),
        false,
    ));
    let token = hex_token("off-token");

    let (status, body) = post(
        &store,
        actor_ctx(&user, Some(&session)),
        "followWorkActivity",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(following(&body), Some(false));

    let (status, body) = post(
        &store,
        actor_ctx(&user, Some(&session)),
        "followWorkActivity",
        json!({ "token": token }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(following(&body), Some(false));
    assert!(load_cards(&pool, &user).await.expect("cards").is_empty());

    let (status, body) = post(
        &store,
        actor_ctx(&user, Some(&session)),
        "registerWorkActivityStarts",
        json!({ "token": token }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.get("json").and_then(|j| j.get("ok")),
        Some(&json!(true))
    );
    assert!(load_starts(&pool, &user).await.expect("starts").is_empty());

    // No session: UNAUTHORIZED on both.
    for (procedure, input) in [
        ("followWorkActivity", json!({ "token": token.clone() })),
        (
            "registerWorkActivityStarts",
            json!({ "token": token.clone() }),
        ),
    ] {
        let (status, _) = post(&store, actor_ctx(&user, None), procedure, input).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{procedure}");
    }
    // Bad token shapes: BAD_REQUEST.
    for bad in ["xyz", &"g".repeat(64), &"a".repeat(63), &"a".repeat(513)] {
        let (status, _) = post(
            &store,
            actor_ctx(&user, Some(&session)),
            "followWorkActivity",
            json!({ "token": bad }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "token {bad:?}");
    }
}

/// Acceptance 12 (W2–W7): registering with work stores a
/// sealed row; re-registering refreshes the session keeping
/// state; another person's token evicts; the sixth card and
/// phone are capped; a phone's earlier start survives its
/// token replacement (W4 stamps the start row).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn registration_rules_with_feature_on() {
    let pool = connect().await;
    let (user, session, tag) = seed_work(&pool, "on").await;
    let (other, other_session, _other_tag) = seed_work(&pool, "other").await;
    let store = Arc::new(PgWorkActivityStore::with_parts(
        pool.clone(),
        KEY.to_owned(),
        true,
    ));
    let token = hex_token("card-main");

    // No token: support check answers true, stores nothing.
    let (status, body) = post(
        &store,
        actor_ctx(&user, Some(&session)),
        "followWorkActivity",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(following(&body), Some(true));
    assert!(load_cards(&pool, &user).await.expect("cards").is_empty());

    // With work: following true, row sealed and openable.
    let (status, body) = post(
        &store,
        actor_ctx(&user, Some(&session)),
        "followWorkActivity",
        json!({ "token": token }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(following(&body), Some(true));
    let cards = load_cards(&pool, &user).await.expect("cards");
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].session_id, session);
    assert_eq!(cards[0].last_state, None);
    assert_ne!(cards[0].ciphertext, token);
    assert_eq!(open_card_token(KEY, &cards[0]).expect("open card"), token);

    // Re-register from a new session: same row, new session.
    let session2 = format!("sess2_{tag}");
    sqlx::query(
        r#"INSERT INTO "session" (id, "userId", token, "expiresAt", "updatedAt")
           VALUES ($1,$2,$3, now() + interval '24 hours', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&session2)
    .bind(&user)
    .bind(format!("tok-{session2}"))
    .execute(&pool)
    .await
    .expect("session2");
    let (status, _) = post(
        &store,
        actor_ctx(&user, Some(&session2)),
        "followWorkActivity",
        json!({ "token": token }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cards = load_cards(&pool, &user).await.expect("cards");
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].session_id, session2);

    // Another person's registration of the same token evicts ours.
    let (status, body) = post(
        &store,
        actor_ctx(&other, Some(&other_session)),
        "followWorkActivity",
        json!({ "token": token }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(following(&body), Some(true));
    assert!(
        load_cards(&pool, &user).await.expect("cards").is_empty(),
        "evicted by the other account"
    );
    assert_eq!(load_cards(&pool, &other).await.expect("cards").len(), 1);

    // No work: following false, nothing stored.
    let quiet_user = format!("quiet_{tag}");
    seed_user(&pool, &quiet_user).await;
    let quiet_sess = format!("sessq_{tag}");
    sqlx::query(
        r#"INSERT INTO "session" (id, "userId", token, "expiresAt", "updatedAt")
           VALUES ($1,$2,$3, now() + interval '24 hours', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&quiet_sess)
    .bind(&quiet_user)
    .bind(format!("tok-{quiet_sess}"))
    .execute(&pool)
    .await
    .expect("quiet session");
    let (status, body) = post(
        &store,
        actor_ctx(&quiet_user, Some(&quiet_sess)),
        "followWorkActivity",
        json!({ "token": hex_token("quiet-card") }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(following(&body), Some(false));
    assert!(
        load_cards(&pool, &quiet_user)
            .await
            .expect("cards")
            .is_empty()
    );

    // Sixth card: oldest by createdAt is evicted.
    let mut tokens = Vec::new();
    for i in 0..6 {
        let tok = hex_token(&format!("cap-{tag}-{i}"));
        let (status, body) = post(
            &store,
            actor_ctx(&user, Some(&session)),
            "followWorkActivity",
            json!({ "token": tok.clone() }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "register {i}");
        assert_eq!(following(&body), Some(true));
        let digest = token_digest(&tok);
        tokens.push(tok);
        // Keep createdAt order strict despite same-millisecond posts.
        if i < 5 {
            sqlx::query(
                r#"UPDATE work_activity_tokens SET "createdAt" = now() - ($1 || ' seconds')::interval
                   WHERE "tokenDigest" = $2"#,
            )
            .bind(5 - i)
            .bind(digest)
            .execute(&pool)
            .await
            .expect("age card");
        }
    }
    let cards = load_cards(&pool, &user).await.expect("cards");
    assert_eq!(cards.len(), 5, "capped at five cards");
    let digests: Vec<&str> = cards
        .iter()
        .map(|card| card.token_digest.as_str())
        .collect();
    assert!(
        !digests.contains(&token_digest(&tokens[0]).as_str()),
        "oldest card evicted"
    );
    assert!(
        digests.contains(&token_digest(&tokens[5]).as_str()),
        "newest card kept"
    );

    // Starts: replacement token keeps the newest startedAt.
    let phone1 = hex_token("phone-1");
    let phone2 = hex_token("phone-2");
    let (status, _) = post(
        &store,
        actor_ctx(&user, Some(&session)),
        "registerWorkActivityStarts",
        json!({ "token": phone1 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // W4 marks the phone as already showing a card.
    let (status, _) = post(
        &store,
        actor_ctx(&user, Some(&session)),
        "followWorkActivity",
        json!({ "token": tokens[5] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let starts = load_starts(&pool, &user).await.expect("starts");
    let stamped = starts
        .iter()
        .find(|row| row.token_digest == token_digest(&phone1))
        .expect("phone row");
    assert_eq!(open_start_token(KEY, stamped).expect("open start"), phone1);
    assert!(
        stamped.started_at.is_some(),
        "start stamped by the card registration"
    );

    // A new token from the same session replaces the phone
    // and carries the newest startedAt forward.
    let (status, _) = post(
        &store,
        actor_ctx(&user, Some(&session)),
        "registerWorkActivityStarts",
        json!({ "token": phone2 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let starts = load_starts(&pool, &user).await.expect("starts");
    assert_eq!(starts.len(), 1, "earlier phone replaced");
    assert_eq!(starts[0].token_digest, token_digest(&phone2));
    assert_eq!(
        starts[0].started_at, stamped.started_at,
        "startedAt carried over"
    );
}
