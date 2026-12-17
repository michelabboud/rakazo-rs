#![allow(dead_code, clippy::too_many_arguments)]

//! TOOL-11 step 5 gated PG acceptance: `threads/answer`
//! over Postgres (plan cases 12–13 plus access): input
//! checks, refusals, outsider/former-member/signed-out,
//! branchless approval card, and restart (fresh mount).

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_thread_answers_pg::{ThreadAnswersPgState, router_with_guard};
use rakazo_contracts::ids::Actor;
use rakazo_db::run_input::{PauseInput, RunLeaseRef, pause_run_in};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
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

struct Fx {
    org: String,
    user: String,
    other: String,
    former: String,
    outsider: String,
    space: String,
    bot: String,
    thread: String,
    task: String,
    run_id: String,
    attempt_id: String,
}

async fn add_user(pool: &PgPool, user: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn add_member(pool: &PgPool, fx_org: &str, user: &str, space: &str) {
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#)
        .bind(format!("member_{user}")).bind(fx_org).bind(user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, $4, 'member', now())"#)
        .bind(format!("sm_{user}")).bind(space).bind(fx_org).bind(user).execute(pool).await.unwrap();
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        other: format!("other_{tag}_{run}"),
        former: format!("former_{tag}_{run}"),
        outsider: format!("outsider_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        task: format!("task_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
        attempt_id: format!("attempt_{tag}_{run}"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org).execute(pool).await.unwrap();
    for user in [&fx.user, &fx.other, &fx.former, &fx.outsider] {
        add_user(pool, user).await;
    }
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.unwrap();
    add_member(pool, &fx.org, &fx.user, &fx.space).await;
    add_member(pool, &fx.org, &fx.other, &fx.space).await;
    add_member(pool, &fx.org, &fx.former, &fx.space).await;
    // Former member: membership revoked after joining.
    sqlx::query(r#"DELETE FROM space_members WHERE "userId" = $1"#)
        .bind(&fx.former)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#)
        .bind(&fx.bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.user)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&fx.attempt_id).bind(&fx.run_id).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), 'user')"#)
        .bind(&fx.run_id).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.space).bind(&fx.user)
        .execute(pool).await.unwrap();
    fx
}

async fn pause_card(pool: &PgPool, fx: &Fx, blocks: Vec<Value>) -> String {
    let mut tx = pool.begin().await.unwrap();
    pause_run_in(
        &mut tx,
        None,
        PauseInput {
            space_id: &fx.space,
            thread_id: &fx.thread,
            bot_id: &fx.bot,
            run_id: &fx.run_id,
            attempt_id: Some(&fx.attempt_id),
            lease: RunLeaseRef {
                owner: "worker-test",
                fence: 7,
            },
            blocks,
            offered_actions: None,
            request_thread_id: None,
        },
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    sqlx::query_scalar(
        r#"SELECT id FROM messages WHERE "threadId" = $1 AND role = 'bot' ORDER BY seq DESC LIMIT 1"#,
    )
    .bind(&fx.thread)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn actor(user: &str, space: &str) -> Actor {
    Actor {
        user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
        email: format!("{user}@example.test"),
        is_deployment_owner: false,
    }
}

fn mount(pool: &PgPool, actors: Vec<(&str, Actor)>) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, actor) in actors {
        tokens.insert(
            token.to_owned(),
            ActorContext {
                actor,
                session_id: Some("session_1".into()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    router_with_guard(
        ThreadAnswersPgState {
            pool: pool.clone(),
            ring: None,
        },
        guard,
    )
}

async fn post(
    app: &axum::Router,
    token: Option<&str>,
    space: &str,
    body: Value,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/rpc/threads/answer")
        .header("content-type", "application/json")
        .header("x-rakazo-space-id", space);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).expect("request builds"))
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn answer_body(fx: &Fx, message_id: &str, answer: &str) -> Value {
    json!({
        "botId": fx.bot,
        "runId": fx.run_id,
        "messageId": message_id,
        "answer": answer,
    })
}

async fn run_status(pool: &PgPool, fx: &Fx) -> String {
    sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
        .bind(&fx.run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Happy path, input checks, refusals, access, restart.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_threads_answer_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ansapi").await;
        let message_id = pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "Pick one", "status": "pending", "actions": [
                {"id": "choice-1", "label": "One"},
                {"id": "choice-2", "label": "Two"},
            ]})],
        )
        .await;
        let actors = vec![
            ("owner-token", actor(&fx.user, &fx.space)),
            ("other-token", actor(&fx.other, &fx.space)),
            ("former-token", actor(&fx.former, &fx.space)),
            ("outsider-token", actor(&fx.outsider, &fx.space)),
        ];
        let app = mount(&pool, actors.clone());

        // Input checks (T11-8 mirrors): dismiss with text,
        // empty answer, remember=true all refuse 400.
        let (status, _) = post(
            &app,
            Some("owner-token"),
            &fx.space,
            json!({"botId": fx.bot, "runId": fx.run_id, "messageId": message_id, "answer": "x", "dismiss": true}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = post(
            &app,
            Some("owner-token"),
            &fx.space,
            answer_body(&fx, &message_id, ""),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = post(
            &app,
            Some("owner-token"),
            &fx.space,
            json!({"botId": fx.bot, "runId": fx.run_id, "messageId": message_id, "answer": "One", "remember": true}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");

        // Wrong message id: conflict, nothing changes.
        let (status, body) = post(
            &app,
            Some("owner-token"),
            &fx.space,
            answer_body(&fx, "msg_missing", "One"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");

        // Another member cannot answer the run owner's card.
        let (status, _) = post(
            &app,
            Some("other-token"),
            &fx.space,
            answer_body(&fx, &message_id, "One"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");

        // Outsider and former member get no hint (404).
        for token in ["outsider-token", "former-token"] {
            let (status, _) = post(
                &app,
                Some(token),
                &fx.space,
                answer_body(&fx, &message_id, "One"),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{token}");
        }

        // Signed out.
        let (status, _) = post(&app, None, &fx.space, answer_body(&fx, &message_id, "One")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Happy path on a fresh mount (restart).
        let app = mount(&pool, actors);
        let (status, body) = post(
            &app,
            Some("owner-token"),
            &fx.space,
            answer_body(&fx, &message_id, "choice-2"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        assert_eq!(run_status(&pool, &fx).await, "queued");

        // Wake enqueued for the answered run.
        let wakes: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM rakazo_jobs WHERE task = 'run.continue' AND payload::text LIKE '%' || $1 || '%'"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(wakes >= 1, "run.continue enqueued");

        // Second answer: conflict.
        let (status, _) = post(
            &app,
            Some("owner-token"),
            &fx.space,
            answer_body(&fx, &message_id, "choice-1"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    })
    .await;
}

/// An approval card whose effect row is gone: CONFLICT
/// and nothing changed (TOOL-5 step 5; the branch
/// requires the intended effect).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_threads_answer_approval_without_effect() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ansbranch").await;
        let message_id = pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "Approve?", "status": "pending", "approvalEffectId": "eff_1", "actions": [
                {"id": "allow", "label": "Allow"},
                {"id": "deny", "label": "Deny"},
            ]})],
        )
        .await;
        let app = mount(&pool, vec![("owner-token", actor(&fx.user, &fx.space))]);
        let (status, _) = post(
            &app,
            Some("owner-token"),
            &fx.space,
            answer_body(&fx, &message_id, "Yes"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");
        let blocks: Value = sqlx::query_scalar(
            r#"SELECT blocks FROM messages WHERE id = $1"#,
        )
        .bind(&message_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(blocks[0]["status"], "pending");
    })
    .await;
}

/// An approval answer over RPC (TOOL-5 step 5): the
/// effect is decided and the `approval.decided` audit
/// lands after commit.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_threads_answer_approval_allow_audits() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ansappr").await;
        let effect_id = format!("eff_{}", nonce());
        sqlx::query(
            r#"INSERT INTO external_effects
                 (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "updatedAt")
               VALUES ($1, $2, $3, 'send_email', $4, 'intended', $5, now())"#,
        )
        .bind(&effect_id)
        .bind(&fx.space)
        .bind(&fx.run_id)
        .bind(format!("{effect_id}-key"))
        .bind(json!({"to": "a@example.test"}))
        .execute(&pool)
        .await
        .unwrap();
        let message_id = pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "Approve?", "status": "pending", "approvalEffectId": effect_id, "actions": [
                {"id": "allow", "label": "Allow"},
                {"id": "always", "label": "Always"},
                {"id": "deny", "label": "Deny"},
            ]})],
        )
        .await;
        let app = mount(&pool, vec![("owner-token", actor(&fx.user, &fx.space))]);
        let (status, _) = post(
            &app,
            Some("owner-token"),
            &fx.space,
            answer_body(&fx, &message_id, "allow"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(run_status(&pool, &fx).await, "queued");
        let effect_status: String = sqlx::query_scalar(
            r#"SELECT status FROM external_effects WHERE id = $1"#,
        )
        .bind(&effect_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(effect_status, "approved");
        let audit: Option<Value> = sqlx::query_scalar(
            r#"SELECT metadata FROM security_events
               WHERE type = 'approval.decided' AND "userId" = $1 AND "spaceId" = $2"#,
        )
        .bind(&fx.user)
        .bind(&fx.space)
        .fetch_optional(&pool)
        .await
        .unwrap();
        let audit = audit.expect("approval.decided audit row");
        assert_eq!(audit["decision"], "allow");
        assert_eq!(audit["effectKind"], "send_email");
        assert_eq!(audit["effectId"], effect_id);
        assert_eq!(audit["runId"], fx.run_id);
    })
    .await;
}
