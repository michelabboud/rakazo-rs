//! Public task durability and access across independently started API routers.

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    response::Response,
};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use rakazo_api::{
    auth_routes::AuthStore,
    auth_store_pg::PgAuthStore,
    public_api::{PublicApiState, PublicTask, TaskStatus, public_api_router},
    store::InMemoryStore,
    store_pg::PgStore,
};
use rakazo_auth::{
    content_crypto::{ContentLocation, is_ciphertext},
    content_rows::{ContentKeyRing, MasterKey, open_mirror_prompt},
    hash_api_key,
};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use tower::ServiceExt;

#[path = "public_task_cases/mod.rs"]
mod review_cases;

const INPUT: &str = "synthetic first message";
const FIRST_REPLY: &str = "synthetic first reply";
const NEXT_REPLY: &str = "synthetic next reply";
const PROVIDER_DETAIL: &str = "synthetic provider diagnostic";
const STREAM_TIMEOUT: Duration = Duration::from_secs(5);

struct Fixture {
    pool: PgPool,
    tag: String,
    user: String,
    other: String,
    space: String,
    bot: String,
    thread: String,
    key: String,
    other_key: String,
}

impl Fixture {
    async fn seed(&self) -> Result<(), sqlx::Error> {
        for (user, key) in [(&self.user, &self.key), (&self.other, &self.other_key)] {
            sqlx::query(
                r#"INSERT INTO "user" (id, email, name, "updatedAt") VALUES ($1, $2, 'Public Task Test', now())"#,
            )
            .bind(user)
            .bind(format!("{user}@example.test"))
            .execute(&self.pool)
            .await?;
            sqlx::query(
                r#"INSERT INTO api_keys (id, "referenceId", key, "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, now(), now())"#,
            )
            .bind(format!("key_{user}"))
            .bind(user)
            .bind(hash_api_key(key))
            .execute(&self.pool)
            .await?;
        }
        sqlx::query(r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Task test',now())"#)
            .bind(&self.tag)
            .execute(&self.pool)
            .await?;
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Task Space')"#,
        )
        .bind(&self.space)
        .bind(&self.tag)
        .execute(&self.pool)
        .await?;
        self.add_sender().await?;
        self.add_member(&self.other).await?;
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1,$2,$3,$1,'owner',now())"#,
        )
        .bind(&self.other)
        .bind(&self.space)
        .bind(&self.tag)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
               VALUES ($1,$2,$3,'Task Bot','blue',now())"#,
        )
        .bind(&self.bot)
        .bind(&self.space)
        .bind(&self.other)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "botId", "userId") VALUES ($1,$2,$3,$4)"#,
        )
        .bind(&self.thread)
        .bind(&self.space)
        .bind(&self.bot)
        .bind(&self.other)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn add_member(&self, user: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, 'owner', now()) ON CONFLICT DO NOTHING"#,
        )
        .bind(format!("member-{user}"))
        .bind(&self.tag)
        .bind(user)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn add_sender(&self) -> Result<(), sqlx::Error> {
        self.add_member(&self.user).await?;
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt")
               VALUES ($1,$2,$3,$1,now())"#,
        )
        .bind(&self.user)
        .bind(&self.space)
        .bind(&self.tag)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn remove_sender(&self) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM space_members WHERE id = $1")
            .bind(&self.user)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn set_paused(&self, paused: bool) -> Result<(), sqlx::Error> {
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = CASE WHEN $2 THEN now() END WHERE id = $1"#)
            .bind(&self.space)
            .bind(paused)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn cleanup(&self) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let users = [self.user.as_str(), self.other.as_str()];
        for statement in [
            r#"DELETE FROM public.rakazo_jobs WHERE payload->>'runId' IN
               (SELECT run_id FROM public.rakazo_runs WHERE thread_id = $1)"#,
            "DELETE FROM public.rakazo_runs WHERE thread_id = $1",
            r#"DELETE FROM events WHERE "threadId" = $1"#,
            r#"DELETE FROM messages WHERE "threadId" = $1"#,
            r#"DELETE FROM thread_reads WHERE "threadId" = $1"#,
            r#"DELETE FROM runs WHERE "threadId" = $1"#,
            r#"DELETE FROM tasks WHERE "threadId" = $1"#,
            "DELETE FROM threads WHERE id = $1",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .bind(&self.thread)
                .execute(&mut *tx)
                .await?;
        }
        for statement in [
            r#"DELETE FROM space_keys WHERE "spaceId" = $1"#,
            r#"DELETE FROM space_members WHERE "spaceId" = $1"#,
            r#"DELETE FROM bots WHERE "spaceId" = $1"#,
            "DELETE FROM spaces WHERE id = $1",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .bind(&self.space)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(r#"DELETE FROM api_keys WHERE "referenceId" = ANY($1)"#)
            .bind(&users[..])
            .execute(&mut *tx)
            .await?;
        sqlx::query(r#"DELETE FROM "user" WHERE id = ANY($1)"#)
            .bind(&users[..])
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM organization WHERE id = $1")
            .bind(&self.tag)
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    }
}

fn ring() -> Arc<ContentKeyRing> {
    let mut material = vec![0; 32];
    getrandom::fill(&mut material).expect("fixture key material");
    Arc::new(ContentKeyRing::new(vec![MasterKey {
        id: "test".to_owned(),
        key: material,
    }]))
}

fn router(pool: &PgPool, ring: &Arc<ContentKeyRing>) -> Router {
    router_with_wait(pool, ring, STREAM_TIMEOUT)
}

fn router_with_wait(pool: &PgPool, ring: &Arc<ContentKeyRing>, wait: Duration) -> Router {
    let auth = AuthStore::new_in_memory().with_pg_backend(Arc::new(PgAuthStore::new(pool.clone())));
    let pg = PgStore::new(pool.clone()).with_content_ring(Some(Arc::clone(ring)));
    public_api_router(
        PublicApiState::live(
            Arc::new(InMemoryStore::new()),
            auth,
            Some(Arc::new(pg)),
            Some(pool.clone()),
        )
        .with_wait_timeout(wait),
    )
}

async fn email_verification_is_a_session_policy(f: &Fixture, ring: &Arc<ContentKeyRing>) {
    let verified: bool = sqlx::query_scalar(r#"SELECT "emailVerified" FROM "user" WHERE id = $1"#)
        .bind(&f.user)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(!verified);
    for (mail_enabled, allowlist) in [
        (false, vec!["example.test".to_owned()]),
        (true, vec![]),
        (true, vec!["example.test".to_owned()]),
    ] {
        let auth = AuthStore::new_in_memory()
            .with_pg_backend(Arc::new(PgAuthStore::new(f.pool.clone())))
            .with_signup_policy(true, allowlist)
            .with_email_enabled(mail_enabled);
        let state = PublicApiState::live(
            Arc::new(InMemoryStore::new()),
            auth,
            Some(Arc::new(
                PgStore::new(f.pool.clone()).with_content_ring(Some(ring.clone())),
            )),
            Some(f.pool.clone()),
        );
        let app = public_api_router(state);
        assert_eq!(
            call(&app, "GET", "/api/v1/models", &f.key, None)
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            call(&app, "GET", "/api/v1/models", "missing", None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
}

async fn call(app: &Router, method: &str, path: &str, key: &str, body: Option<Value>) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn read_task(response: Response, status: StatusCode) -> PublicTask {
    let got = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(got, status, "body: {}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).expect("public task shape")
}

async fn frame(body: &mut axum::body::BodyDataStream) -> String {
    let bytes = tokio::time::timeout(STREAM_TIMEOUT, body.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn set_run(pool: &PgPool, run: &str, status: &str, events: Value) -> DateTime<Utc> {
    sqlx::query_scalar(
        "UPDATE public.rakazo_runs SET status = $2, events = $3, updated_at = clock_timestamp()
         WHERE run_id = $1 RETURNING updated_at",
    )
    .bind(run)
    .bind(status)
    .bind(events)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn read_and_continue(f: &Fixture, _url: &str, ring: &Arc<ContentKeyRing>) {
    let a = router(&f.pool, ring);
    let b_pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with((*f.pool.connect_options()).clone())
        .await
        .expect("connect second router");
    let b = router(&b_pool, ring);
    let created = read_task(
        call(
            &a,
            "POST",
            "/api/v1/tasks",
            &f.key,
            Some(json!({"bot": f.bot, "input": INPUT})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(created.status, TaskStatus::Working);
    let task_path = format!("/api/v1/tasks/{}", created.id);
    let events_path = format!("{task_path}/events");
    let follow_path = format!("{task_path}/messages");
    let stored = sqlx::query(
        r#"SELECT r.task_id, r.space_id, r.user_id, r.created_at, r.updated_at, r.model_provider, r.model_id,
                  r.prompt, m.blocks::text AS blocks, m."clientNonce" AS nonce, m."authorUserId" AS author,
                  EXISTS (SELECT 1 FROM public.rakazo_jobs j
                          WHERE j.key = 'run:' || r.run_id AND j.task = 'run.continue') AS wake
           FROM public.rakazo_runs r JOIN messages m ON m."runId" = r.run_id AND m.role = 'user'
           WHERE r.run_id = $1"#,
    )
    .bind(&created.id)
    .fetch_one(&f.pool)
    .await
    .expect("durable send created chat message and run");
    assert_eq!(stored.get::<String, _>("task_id"), created.id);
    assert_eq!(stored.get::<String, _>("space_id"), f.space);
    assert_eq!(stored.get::<String, _>("user_id"), f.user);
    assert_eq!(stored.get::<String, _>("author"), f.user);
    let nonce = stored.get::<String, _>("nonce");
    assert!(nonce.starts_with("api:") && nonce.len() > "api:".len());
    assert!(stored.get::<bool, _>("wake"));
    assert!(
        !stored.get::<String, _>("blocks").contains(INPUT),
        "chat blocks are sealed"
    );
    let prompt = stored.get::<String, _>("prompt");
    assert!(is_ciphertext(&prompt));
    let opened = open_mirror_prompt(
        ring,
        &ContentLocation {
            table: "rakazo_runs".to_owned(),
            column: "prompt".to_owned(),
            row_id: created.id.clone(),
            owner: f.thread.clone(),
        },
        &prompt,
    )
    .expect("worker can open the prompt");
    assert!(opened == INPUT, "worker receives the submitted input");
    for (column, env, default) in [
        ("model_provider", "MODEL_PROVIDER", "openrouter"),
        ("model_id", "MODEL_ID", "openrouter/auto"),
    ] {
        let configured = std::env::var(env)
            .ok()
            .filter(|value| !value.trim().is_empty());
        assert_eq!(
            stored.get::<String, _>(column),
            configured.as_deref().unwrap_or(default)
        );
    }
    assert_eq!(
        created.created_at,
        rakazo_api::store_pg::iso_of(stored.get("created_at"))
    );
    assert_eq!(
        created.updated_at,
        rakazo_api::store_pg::iso_of(stored.get("updated_at"))
    );
    let from_b = read_task(
        call(&b, "GET", &task_path, &f.key, None).await,
        StatusCode::OK,
    )
    .await;
    assert!(from_b == created, "independent API reads the stored task");
    assert_eq!(
        call(&b, "GET", &task_path, &f.other_key, None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &b,
            "POST",
            &follow_path,
            &f.other_key,
            Some(json!({"input": "wrong person"}))
        )
        .await
        .status(),
        StatusCode::NOT_FOUND,
    );

    let response = call(&b, "GET", &events_path, &f.key, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut live = response.into_body().into_data_stream();
    assert!(frame(&mut live).await.contains("event: task"));
    let first_update = set_run(
        &f.pool,
        &created.id,
        "waiting_input",
        json!([
            {"kind": "text", "payload": {"text": FIRST_REPLY}},
            {"kind": "ask", "payload": {"text": "synthetic pending question"}},
        ]),
    )
    .await;
    let waiting = frame(&mut live).await;
    assert!(waiting.contains("needs_input") && waiting.contains("synthetic pending question"));
    drop(live);
    let fresh = read_task(
        call(&b, "GET", &task_path, &f.key, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(fresh.updated_at, rakazo_api::store_pg::iso_of(first_update));
    let next = read_task(
        call(
            &b,
            "POST",
            &follow_path,
            &f.key,
            Some(json!({"input": "synthetic answer"})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(next.id, created.id);
    assert_eq!(next.created_at, created.created_at);
    assert_eq!(next.status, TaskStatus::Working);
    assert!(
        next.output == FIRST_REPLY,
        "follow-up retains earlier output"
    );
    assert!(next.question.is_none());
    let follow_run: String = sqlx::query_scalar(
        "SELECT run_id FROM public.rakazo_runs WHERE task_id = $1 AND run_id <> $1",
    )
    .bind(&created.id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_ne!(follow_run, created.id);
    let next_nonce: String =
        sqlx::query_scalar(r#"SELECT "clientNonce" FROM messages WHERE "runId" = $1"#)
            .bind(&follow_run)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(next_nonce.starts_with("api:") && next_nonce != nonce);
    assert_eq!(
        call(
            &b,
            "GET",
            &format!("/api/v1/tasks/{follow_run}"),
            &f.key,
            None
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );

    let response = call(&b, "GET", &events_path, &f.key, None).await;
    let mut revoked = response.into_body().into_data_stream();
    assert!(frame(&mut revoked).await.contains("event: task"));
    sqlx::query(r#"UPDATE api_keys SET enabled = false WHERE "referenceId" = $1"#)
        .bind(&f.user)
        .execute(&f.pool)
        .await
        .unwrap();
    let failure = frame(&mut revoked).await;
    assert!(failure.contains("event: error") && failure.contains("401"));
    assert!(!failure.contains(FIRST_REPLY));
    drop(revoked);
    sqlx::query(r#"UPDATE api_keys SET enabled = true WHERE "referenceId" = $1"#)
        .bind(&f.user)
        .execute(&f.pool)
        .await
        .unwrap();

    // The stream's database can disappear independently of the worker's.
    let response = call(&b, "GET", &events_path, &f.key, None).await;
    let mut live = response.into_body().into_data_stream();
    assert!(frame(&mut live).await.contains("event: task"));
    b_pool.close().await;
    let failure = frame(&mut live).await;
    assert!(failure.contains("event: error") && failure.contains("503"));
    assert!(!failure.contains(FIRST_REPLY));
    let outage = call(&b, "GET", &task_path, &f.key, None).await;
    assert_eq!(outage.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(outage.headers().contains_key(header::RETRY_AFTER));
    drop((a, b, live));

    let restarted = router(&f.pool, ring);
    let after_outage = read_task(
        call(&restarted, "GET", &task_path, &f.key, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(after_outage.status, TaskStatus::Working);
    let final_update = set_run(
        &f.pool,
        &follow_run,
        "failed",
        json!([
            {"kind": "text", "payload": {"text": NEXT_REPLY}},
            {"kind": "error", "payload": {"message": PROVIDER_DETAIL}},
        ]),
    )
    .await;
    let failed = read_task(
        call(&restarted, "GET", &task_path, &f.key, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(failed.status, TaskStatus::Failed);
    assert_eq!(
        failed.error.as_deref(),
        Some("The bot could not finish this task")
    );
    assert_eq!(failed.created_at, created.created_at);
    // The host clock may step back between two updates; the task keeps the latest.
    let latest = after_outage.updated_at.max(rakazo_api::store_pg::iso_of(final_update));
    assert_eq!(failed.updated_at, latest);
    assert!(
        failed.output == format!("{FIRST_REPLY}\n\n{NEXT_REPLY}"),
        "runs project in creation order"
    );

    f.set_paused(true).await.unwrap();
    assert_eq!(
        call(&restarted, "GET", &task_path, &f.key, None)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&restarted, "GET", &events_path, &f.key, None)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &restarted,
            "POST",
            &follow_path,
            &f.key,
            Some(json!({"input": "paused"}))
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    f.set_paused(false).await.unwrap();
    f.remove_sender().await.unwrap();
    assert_eq!(
        call(&restarted, "GET", &task_path, &f.key, None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    f.add_sender().await.unwrap();
    sqlx::query(r#"UPDATE spaces SET "deletingAt" = now() WHERE id = $1"#)
        .bind(&f.space)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        call(&restarted, "GET", &task_path, &f.key, None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    sqlx::query(r#"UPDATE spaces SET "deletingAt" = NULL WHERE id = $1"#)
        .bind(&f.space)
        .execute(&f.pool)
        .await
        .unwrap();

    let new_task = read_task(
        call(
            &restarted,
            "POST",
            &follow_path,
            &f.key,
            Some(json!({"input": "after settlement"})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_ne!(new_task.id, created.id);
    assert!(new_task.output.is_empty());
}

async fn legacy_task_and_wait(f: &Fixture, ring: &Arc<ContentKeyRing>) {
    let app = router(&f.pool, ring);
    let legacy = format!("legacy_{}", f.tag);
    sqlx::query(
        "INSERT INTO public.rakazo_runs (run_id, bot_id, thread_id, prompt, status)
         VALUES ($1,$2,$3,'synthetic legacy prompt','running')",
    )
    .bind(&legacy)
    .bind(&f.bot)
    .bind(&f.thread)
    .execute(&f.pool)
    .await
    .unwrap();
    let path = format!("/api/v1/tasks/{legacy}");
    assert_eq!(
        call(&app, "GET", &path, &f.other_key, None).await.status(),
        StatusCode::OK
    );
    sqlx::query("DELETE FROM space_members WHERE id = $1")
        .bind(&f.other)
        .execute(&f.pool)
        .await
        .unwrap();
    for task in [&path, "/api/v1/tasks/missing"] {
        assert_eq!(
            call(&app, "GET", task, &f.other_key, None).await.status(),
            StatusCode::NOT_FOUND
        );
    }
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $1, 'owner', now())"#,
    )
    .bind(&f.other)
    .bind(&f.space)
    .bind(&f.tag)
    .execute(&f.pool)
    .await
    .unwrap();
    let answer = read_task(
        call(
            &app,
            "POST",
            &format!("{path}/messages"),
            &f.key,
            Some(json!({"input":"legacy follow-up"})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(answer.id, legacy);
    assert_eq!(
        call(&app, "GET", &path, &f.other_key, None).await.status(),
        StatusCode::NOT_FOUND
    );

    let existing: Vec<String> =
        sqlx::query_scalar("SELECT run_id FROM public.rakazo_runs WHERE thread_id = $1")
            .bind(&f.thread)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    let key = f.key.clone();
    let request = tokio::spawn(async move {
        let body =
            json!({"model": "Task Bot", "messages": [{"role":"user", "content":"synthetic wait"}]});
        call(&app, "POST", "/api/v1/chat/completions", &key, Some(body)).await
    });
    let run: String =
        tokio::time::timeout(STREAM_TIMEOUT, async {
            loop {
                let latest = sqlx::query_scalar(
                "SELECT run_id FROM public.rakazo_runs WHERE thread_id = $1 AND run_id <> ALL($2)",
            ).bind(&f.thread).bind(&existing).fetch_optional(&f.pool).await.unwrap();
                if let Some(run) = latest {
                    return run;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("wait dispatched a new run");
    set_run(
        &f.pool,
        &run,
        "completed",
        json!([
            {"kind":"text", "payload":{"text": NEXT_REPLY}},
        ]),
    )
    .await;
    let response = tokio::time::timeout(STREAM_TIMEOUT, request)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let chat: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        chat["choices"][0]["message"]["content"] == NEXT_REPLY,
        "wait returns worker output"
    );
}

async fn task_row_counts(f: &Fixture) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        r#"SELECT (SELECT COUNT(*) FROM messages WHERE "threadId" = $1),
                  (SELECT COUNT(*) FROM events WHERE "threadId" = $1),
                  (SELECT COUNT(*) FROM public.rakazo_runs WHERE thread_id = $1),
                  (SELECT COUNT(*) FROM public.rakazo_jobs WHERE payload->>'runId' IN
                      (SELECT run_id FROM public.rakazo_runs WHERE thread_id = $1))"#,
    )
    .bind(&f.thread)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn install_rejection(f: &Fixture) -> Result<(), sqlx::Error> {
    // Generated identifiers contain only fixed prefixes and lowercase hex.
    let name = format!("reject_wake_{}", f.tag);
    let bot = &f.bot;
    let ddl = format!(
        r#"
        CREATE FUNCTION public.{name}() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF EXISTS (SELECT 1 FROM public.rakazo_runs
                       WHERE run_id = NEW.payload->>'runId' AND bot_id = TG_ARGV[0]) THEN
                RAISE EXCEPTION 'synthetic enqueue failure';
            END IF;
            RETURN NEW;
        END;
        $$;
        CREATE TRIGGER {name} BEFORE INSERT ON public.rakazo_jobs FOR EACH ROW
            EXECUTE FUNCTION public.{name}('{bot}');
    "#
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl.as_str()))
        .execute(&f.pool)
        .await?;
    Ok(())
}

async fn remove_rejection(f: &Fixture) -> Result<(), sqlx::Error> {
    let name = format!("reject_wake_{}", f.tag);
    let ddl = format!(
        "DROP TRIGGER IF EXISTS {name} ON public.rakazo_jobs; DROP FUNCTION IF EXISTS public.{name}();"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl.as_str()))
        .execute(&f.pool)
        .await?;
    Ok(())
}

async fn failed_wake_rolls_back(f: &Fixture, ring: &Arc<ContentKeyRing>) {
    let before = task_row_counts(f).await;
    let app = router(&f.pool, ring);
    let failure = call(
        &app,
        "POST",
        "/api/v1/tasks",
        &f.key,
        Some(json!({"bot": f.bot, "input": "synthetic rolled-back message"})),
    )
    .await;
    assert_eq!(failure.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(failure.headers().contains_key(header::RETRY_AFTER));
    let bytes = axum::body::to_bytes(failure.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["status"], 503);
    assert!(body.get("id").is_none());
    assert!(!String::from_utf8_lossy(&bytes).contains("synthetic"));
    assert_eq!(
        task_row_counts(f).await,
        before,
        "send rolls back chat, event, run and wake"
    );
}

async fn app_send_and_manual_fire(f: &Fixture, ring: &Arc<ContentKeyRing>) {
    let store = PgStore::new(f.pool.clone()).with_content_ring(Some(Arc::clone(ring)));
    let actor = rakazo_contracts::ids::Actor {
        user_id: rakazo_contracts::ids::Id::new(f.user.clone()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(f.space.clone()).unwrap(),
        email: format!("{}@example.test", f.user),
        is_deployment_owner: false,
    };
    let input =
        serde_json::from_value(json!({"botId": f.bot, "text": "synthetic app send"})).unwrap();
    let (receipt, _) = store.send_message_detailed(&actor, &input).await.unwrap();
    let app = router(&f.pool, ring);
    let app_task = read_task(
        call(
            &app,
            "GET",
            &format!("/api/v1/tasks/{}", receipt.task_id),
            &f.key,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(app_task.id, receipt.task_id);
    assert_eq!(app_task.status, TaskStatus::Working);
    assert_eq!(
        call(
            &app,
            "GET",
            &format!("/api/v1/tasks/{}", receipt.task_id),
            &f.other_key,
            None
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );

    let repo = rakazo_db::RoutineRepository::new(f.pool.clone()).with_keyring(Arc::clone(ring));
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, crons, active, "updatedAt")
           VALUES ($1, $2, $3, $4, 'Routine', 'synthetic routine', ARRAY['@once'], true, now())"#,
    )
    .bind(format!("routine_{}", f.tag))
    .bind(&f.space)
    .bind(&f.bot)
    .bind(&f.user)
    .execute(&f.pool)
    .await
    .unwrap();
    let routine_task = format!("manual_task_{}", f.tag);
    let run = format!("manual_run_{}", f.tag);
    let now = Utc::now();
    repo.create_test_run(
        &f.space,
        &f.user,
        &format!("routine_{}", f.tag),
        &f.bot,
        &f.thread,
        "synthetic routine",
        None,
        &routine_task,
        &run,
        None,
        None,
        None,
        now.timestamp_millis(),
    )
    .await
    .unwrap();
    let manual = read_task(
        call(
            &app,
            "GET",
            &format!("/api/v1/tasks/{routine_task}"),
            &f.key,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(manual.id, routine_task);
    assert_eq!(manual.created_at, rakazo_api::store_pg::iso_of(now));
    assert_eq!(manual.status, TaskStatus::Working);
}

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_public_tasks_durable_scoped_and_atomic() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    pg_test_schema::with_schema(async move |pool| {
    rakazo_db::public_tasks::ensure_run_schema(&pool)
        .await
        .expect("install run schema");
    rakazo_db::PgJobQueue::new(pool.clone())
        .migrate()
        .await
        .expect("install queue schema");
    let mut entropy = [0; 12];
    getrandom::fill(&mut entropy).expect("fixture identifiers");
    let tag: String = entropy.iter().map(|byte| format!("{byte:02x}")).collect();
    let f = Arc::new(Fixture {
        pool,
        user: format!("user_{tag}"),
        other: format!("other_{tag}"),
        space: format!("space_{tag}"),
        bot: format!("bot_{tag}"),
        thread: format!("thread_{tag}"),
        key: format!("rkz_sender_{tag}"),
        other_key: format!("rkz_other_{tag}"),
        tag,
    });
    let test_fixture = Arc::clone(&f);
    let result = tokio::spawn(async move {
        let f = test_fixture;
        let ring = ring();
        f.seed().await.expect("seed owned task fixtures");
        email_verification_is_a_session_policy(&f, &ring).await;
        install_rejection(&f)
            .await
            .expect("install fixture enqueue rejection");
        failed_wake_rolls_back(&f, &ring).await;
        remove_rejection(&f)
            .await
            .expect("remove fixture enqueue rejection");
        read_and_continue(&f, &url, &ring).await;
        legacy_task_and_wait(&f, &ring).await;
        app_send_and_manual_fire(&f, &ring).await;
        review_cases::concurrent_creates_and_queued_followup(&f, &ring).await;
        review_cases::superseding_is_scoped(&f, &ring).await;
        review_cases::wait_and_stream_recover_after_dispatch(&f, &ring).await;
        review_cases::chat_stream_survives_healthy_wait_and_bounds_outage(&f, &url, &ring).await;
        review_cases::public_send_bot_lock_modes(&f, &ring).await;
        review_cases::unchanged_poll_checks_each_grant(&f, &ring).await;
        review_cases::unavailable_bot_or_thread(&f, &ring).await;
    })
    .await;
    let trigger_cleanup = remove_rejection(&f).await;
    let fixture_cleanup = f.cleanup().await;
    trigger_cleanup.expect("remove owned enqueue rejection");
    fixture_cleanup.expect("clean up owned task fixtures");
    result.expect("public task scenario");
    })
    .await;
}
