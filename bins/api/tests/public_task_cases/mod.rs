use super::*;

async fn create(app: &Router, f: &Fixture, text: &str) -> PublicTask {
    read_task(
        call(
            app,
            "POST",
            "/api/v1/tasks",
            &f.key,
            Some(json!({"bot": f.bot, "input": text})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await
}

async fn status(pool: &PgPool, run_id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM public.rakazo_runs WHERE run_id = $1")
        .bind(run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

pub(super) async fn concurrent_creates_and_queued_followup(
    f: &Fixture,
    ring: &Arc<ContentKeyRing>,
) {
    let a = router(&f.pool, ring);
    let b = router(&f.pool, ring);
    let (one, two) = tokio::join!(
        create(&a, f, "synthetic first input"),
        create(&b, f, "synthetic independent input"),
    );
    assert_ne!(one.id, two.id);
    for id in [&one.id, &two.id] {
        assert_eq!(status(&f.pool, id).await, "queued");
        let wake: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM public.rakazo_jobs WHERE key = 'run:' || $1 AND task = 'run.continue')",
        )
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert!(wake);
    }
    let joined = read_task(
        call(
            &b,
            "POST",
            &format!("/api/v1/tasks/{}/messages", one.id),
            &f.key,
            Some(json!({"input":"synthetic follow-up input"})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(joined.id, one.id);
    assert_eq!(status(&f.pool, &one.id).await, "queued");
    assert_eq!(status(&f.pool, &two.id).await, "queued");
    let opened = worker_prompt(f, ring, &one.id).await;
    assert!(opened == "synthetic first input\n\nsynthetic follow-up input");
    let messages: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(DISTINCT "clientNonce") FROM messages WHERE "runId" = $1 AND role = 'user'"#,
    )
    .bind(&one.id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(messages, 2);

    sqlx::query(
        "UPDATE public.rakazo_jobs SET attempts = 1, locked_by = 'fixture_worker', locked_at = now()
         WHERE key = 'run:' || $1",
    )
    .bind(&two.id)
    .execute(&f.pool)
    .await
    .unwrap();
    let follow = read_task(
        call(
            &b,
            "POST",
            &format!("/api/v1/tasks/{}/messages", two.id),
            &f.key,
            Some(json!({"input":"synthetic later input"})),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(follow.id, two.id);
    let later_run: String = sqlx::query_scalar(
        "SELECT run_id FROM public.rakazo_runs WHERE task_id = $1 AND run_id <> $1",
    )
    .bind(&two.id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(worker_prompt(f, ring, &two.id).await == "synthetic independent input");
    assert!(worker_prompt(f, ring, &later_run).await == "synthetic later input");
    assert_eq!(status(&f.pool, &two.id).await, "queued");
    assert_eq!(status(&f.pool, &later_run).await, "queued");

    // An older deployment could have finished the successor first.
    let path = format!("/api/v1/tasks/{}", two.id);
    set_run(&f.pool, &two.id, "running", json!([])).await;
    set_run(
        &f.pool,
        &later_run,
        "completed",
        json!([
            {"kind": "done", "payload": {"text": NEXT_REPLY}},
        ]),
    )
    .await;
    let task = read_task(call(&b, "GET", &path, &f.key, None).await, StatusCode::OK).await;
    assert_eq!(task.status, TaskStatus::Working);
    set_run(
        &f.pool,
        &two.id,
        "completed",
        json!([
            {"kind": "done", "payload": {"text": FIRST_REPLY}},
        ]),
    )
    .await;
    let task = read_task(call(&b, "GET", &path, &f.key, None).await, StatusCode::OK).await;
    assert_eq!(task.status, TaskStatus::Completed);
    assert!(task.output == format!("{FIRST_REPLY}\n\n{NEXT_REPLY}"));
}

async fn worker_prompt(f: &Fixture, ring: &ContentKeyRing, run_id: &str) -> String {
    let prompt: String =
        sqlx::query_scalar("SELECT prompt FROM public.rakazo_runs WHERE run_id = $1")
            .bind(run_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    open_mirror_prompt(
        ring,
        &ContentLocation {
            table: "rakazo_runs".to_owned(),
            column: "prompt".to_owned(),
            row_id: run_id.to_owned(),
            owner: f.thread.clone(),
        },
        &prompt,
    )
    .expect("worker can open the durable prompt")
}

async fn app_send(store: &PgStore, f: &Fixture, user: &str) -> String {
    use rakazo_contracts::ids::{Actor, Id};
    let actor = Actor {
        user_id: Id::new(user).unwrap(),
        space_id: Id::new(f.space.clone()).unwrap(),
        email: format!("{user}@example.test"),
        is_deployment_owner: false,
    };
    let input =
        serde_json::from_value(json!({"botId": f.bot, "text": "synthetic app input"})).unwrap();
    let (receipt, _) = store.send_message_detailed(&actor, &input).await.unwrap();
    receipt.run_id
}

pub(super) async fn superseding_is_scoped(f: &Fixture, ring: &Arc<ContentKeyRing>) {
    let store = PgStore::new(f.pool.clone()).with_content_ring(Some(Arc::clone(ring)));
    let app = router(&f.pool, ring);
    let mine = app_send(&store, f, &f.user).await;
    let theirs = app_send(&store, f, &f.other).await;
    let public = create(&app, f, "synthetic public input").await;
    let routine = format!("manual_run_{}", f.tag);
    assert_eq!(status(&f.pool, &mine).await, "queued");
    let legacy = format!("legacy_queue_{}", f.tag);
    let reaction = format!("reaction_{}", f.tag);
    for (id, trigger) in [(&legacy, None), (&reaction, Some("reaction"))] {
        sqlx::query(
            "INSERT INTO public.rakazo_runs (run_id, bot_id, thread_id, space_id, user_id, prompt, status, trigger)
             VALUES ($1,$2,$3,$4,$5,'synthetic fixture input','queued',$6)",
        )
        .bind(id)
        .bind(&f.bot)
        .bind(&f.thread)
        .bind(&f.space)
        .bind(&f.user)
        .bind(trigger)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let newest = app_send(&store, f, &f.user).await;
    assert_eq!(status(&f.pool, &mine).await, "cancelled");
    assert_eq!(status(&f.pool, &reaction).await, "cancelled");
    for run_id in [theirs, public.id, routine, legacy, newest] {
        assert_eq!(status(&f.pool, &run_id).await, "queued");
    }
}

pub(super) async fn unavailable_bot_or_thread(f: &Fixture, ring: &Arc<ContentKeyRing>) {
    let app = router(&f.pool, ring);
    let task = create(&app, f, "synthetic active task").await;
    for change in [
        r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#,
        r#"UPDATE bots SET "archivedAt" = NULL, "conversationMode" = 'private' WHERE id = $1"#,
    ] {
        sqlx::query(sqlx::AssertSqlSafe(change))
            .bind(&f.bot)
            .execute(&f.pool)
            .await
            .unwrap();
        let count = task_row_counts(f).await;
        let unavailable = call(
            &app,
            "POST",
            "/api/v1/tasks",
            &f.key,
            Some(json!({"bot": f.bot, "input":"synthetic unavailable input"})),
        )
        .await;
        assert_eq!(unavailable.status(), StatusCode::NOT_FOUND);
        assert!(unavailable.headers().get(header::RETRY_AFTER).is_none());
        let follow_up = call(
            &app,
            "POST",
            &format!("/api/v1/tasks/{}/messages", task.id),
            &f.key,
            Some(json!({"input":"synthetic unavailable follow-up"})),
        )
        .await;
        assert_eq!(follow_up.status(), StatusCode::NOT_FOUND);
        assert_eq!(task_row_counts(f).await, count);
        let listed = call(&app, "GET", "/api/v1/models", &f.key, None).await;
        assert_eq!(listed.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(listed.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["data"], json!([]));
    }
    sqlx::query(r#"UPDATE bots SET "conversationMode" = 'shared' WHERE id = $1"#)
        .bind(&f.bot)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE threads SET "memberBotId" = $2, "memberUserId" = $3, "botId" = NULL WHERE id = $1"#)
        .bind(&f.thread)
        .bind(&f.bot)
        .bind(&f.other)
        .execute(&f.pool)
        .await
        .unwrap();
    let missing_thread = call(
        &app,
        "POST",
        "/api/v1/tasks",
        &f.key,
        Some(json!({"bot": f.bot, "input":"synthetic absent thread input"})),
    )
    .await;
    assert_eq!(missing_thread.status(), StatusCode::NOT_FOUND);
    assert!(missing_thread.headers().get(header::RETRY_AFTER).is_none());
}

fn chat_input(stream: bool) -> Value {
    json!({
        "model": "Task Bot",
        "messages": [{"role":"user", "content":"synthetic chat input"}],
        "stream": stream,
    })
}

pub(super) async fn chat_stream_survives_healthy_wait_and_bounds_outage(
    f: &Fixture,
    url: &str,
    ring: &Arc<ContentKeyRing>,
) {
    const WAIT: Duration = Duration::from_millis(700);
    const PAST_WAIT: Duration = Duration::from_millis(900);
    let _ = url;
    let stream_pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with((*f.pool.connect_options()).clone())
        .await
        .unwrap();
    let app = router_with_wait(&stream_pool, ring, WAIT);
    let open = || {
        call(
            &app,
            "POST",
            "/api/v1/chat/completions",
            &f.key,
            Some(chat_input(true)),
        )
    };

    let stream = open().await;
    assert_eq!(stream.status(), StatusCode::OK);
    let run_id = stream.headers()["x-rakazo-task-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(stream.headers().get(header::RETRY_AFTER).is_none());
    let mut live = stream.into_body().into_data_stream();
    assert!(frame(&mut live).await.contains("\"role\":\"assistant\""));
    assert!(tokio::time::timeout(PAST_WAIT, live.next()).await.is_err());
    set_run(
        &f.pool,
        &run_id,
        "completed",
        json!([
            {"kind": "done", "payload": {"text": NEXT_REPLY}},
        ]),
    )
    .await;
    let finished = frame(&mut live).await;
    assert!(finished.contains(NEXT_REPLY) && finished.contains("\"finish_reason\":\"stop\""));
    assert!(frame(&mut live).await.contains("[DONE]"));

    let stream = open().await;
    assert_eq!(stream.status(), StatusCode::OK);
    assert!(stream.headers().get(header::RETRY_AFTER).is_none());
    let mut live = stream.into_body().into_data_stream();
    assert!(frame(&mut live).await.contains("\"role\":\"assistant\""));
    stream_pool.close().await;
    let bytes = tokio::time::timeout(PAST_WAIT, live.next())
        .await
        .expect("outage must finish within the wait budget plus scheduling margin")
        .unwrap()
        .unwrap();
    let finished = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(finished.contains("\"finish_reason\":\"length\""));
    assert!(!finished.to_ascii_lowercase().contains("retry"));
    assert!(frame(&mut live).await.contains("[DONE]"));
}

pub(super) async fn public_send_bot_lock_modes(f: &Fixture, ring: &Arc<ContentKeyRing>) {
    let app = router(&f.pool, ring);
    let send = || {
        call(
            &app,
            "POST",
            "/api/v1/tasks",
            &f.key,
            Some(json!({"bot": f.bot, "input": "synthetic lock test"})),
        )
    };
    let mut key_share = f.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM bots WHERE id = $1 FOR KEY SHARE")
        .bind(&f.bot)
        .fetch_one(&mut *key_share)
        .await
        .unwrap();
    let response = tokio::time::timeout(STREAM_TIMEOUT, send()).await;
    key_share.rollback().await.unwrap();
    assert_eq!(
        response.expect("send must coexist with key share").status(),
        StatusCode::CREATED
    );

    for change in [
        r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#,
        r#"UPDATE bots SET "conversationMode" = 'private' WHERE id = $1"#,
    ] {
        let before = task_row_counts(f).await;
        let mut writer = f.pool.begin().await.unwrap();
        let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *writer)
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(change))
            .bind(&f.bot)
            .execute(&mut *writer)
            .await
            .unwrap();
        let send = send();
        tokio::pin!(send);
        let reader_blocked = tokio::time::timeout(STREAM_TIMEOUT, async {
            loop {
                let blocked: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
                ).bind(writer_pid).fetch_one(&f.pool).await.unwrap();
                if blocked {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        tokio::select! {
            _ = &mut send => panic!("send completed before the bot change committed"),
            blocked = reader_blocked => blocked.expect("send must wait for the bot writer"),
        }
        writer.commit().await.unwrap();
        let response = tokio::time::timeout(STREAM_TIMEOUT, send).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(task_row_counts(f).await, before);
        sqlx::query(
            r#"UPDATE bots SET "archivedAt" = NULL, "conversationMode" = 'shared' WHERE id = $1"#,
        )
        .bind(&f.bot)
        .execute(&f.pool)
        .await
        .unwrap();
    }
}

pub(super) async fn wait_and_stream_recover_after_dispatch(
    f: &Fixture,
    ring: &Arc<ContentKeyRing>,
) {
    const STREAM_WAIT: Duration = Duration::from_secs(2);
    const FIRST_FAILURE: Duration = Duration::from_millis(650);
    let app = router(&f.pool, ring);
    let existing: Vec<String> =
        sqlx::query_scalar("SELECT run_id FROM public.rakazo_runs WHERE thread_id = $1")
            .bind(&f.thread)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    let mut wait = tokio::spawn({
        let app = app.clone();
        let key = f.key.clone();
        async move {
            call(
                &app,
                "POST",
                "/api/v1/chat/completions",
                &key,
                Some(chat_input(false)),
            )
            .await
        }
    });
    let wait_id: String = tokio::time::timeout(STREAM_TIMEOUT, async {
        loop {
            let id = sqlx::query_scalar(
                "SELECT run_id FROM public.rakazo_runs WHERE thread_id = $1 AND run_id <> ALL($2)",
            )
            .bind(&f.thread)
            .bind(&existing)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
            if let Some(id) = id {
                return id;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("wait dispatched a task");

    let stream_app = router_with_wait(&f.pool, ring, STREAM_WAIT);
    let stream = call(
        &stream_app,
        "POST",
        "/api/v1/chat/completions",
        &f.key,
        Some(chat_input(true)),
    )
    .await;
    assert_eq!(stream.status(), StatusCode::OK);
    let stream_id = stream.headers()["x-rakazo-task-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(stream.headers().get(header::RETRY_AFTER).is_none());
    assert_ne!(stream_id, wait_id);
    for id in [&wait_id, &stream_id] {
        set_run(&f.pool, id, "running", json!({})).await;
        let response = call(&app, "GET", &format!("/api/v1/tasks/{id}"), &f.key, None).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    let mut live = stream.into_body().into_data_stream();
    assert!(frame(&mut live).await.contains("\"role\":\"assistant\""));
    let (live_pending, wait_pending) = tokio::join!(
        tokio::time::timeout(FIRST_FAILURE, live.next()),
        tokio::time::timeout(FIRST_FAILURE, &mut wait),
    );
    assert!(live_pending.is_err() && wait_pending.is_err());

    // The first healthy poll has the same public snapshot as the committed one.
    set_run(&f.pool, &stream_id, "running", json!([])).await;
    assert!(
        tokio::time::timeout(STREAM_WAIT, live.next())
            .await
            .is_err()
    );

    for id in [&wait_id, &stream_id] {
        set_run(
            &f.pool,
            id,
            "completed",
            json!([{"kind": "done", "payload": {"text": NEXT_REPLY}}]),
        )
        .await;
    }

    let response = tokio::time::timeout(STREAM_TIMEOUT, wait)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-rakazo-task-id"], wait_id);
    assert!(response.headers().get(header::RETRY_AFTER).is_none());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(body["choices"][0]["message"]["content"] == NEXT_REPLY);

    assert!(frame(&mut live).await.contains(NEXT_REPLY));
    assert!(frame(&mut live).await.contains("[DONE]"));
}

pub(super) async fn unchanged_poll_checks_each_grant(f: &Fixture, ring: &Arc<ContentKeyRing>) {
    use rakazo_db::public_tasks::{TaskAccess, TaskViewer, poll_public_task};
    let app = router(&f.pool, ring);
    let task = create(&app, f, "synthetic poll fixture").await;
    let key_id = format!("key_{}", f.user);
    let other_key_id = format!("key_{}", f.other);
    let viewers = [
        TaskViewer {
            user_id: &f.user,
            key_id: Some(&key_id),
        },
        TaskViewer {
            user_id: &f.other,
            key_id: Some(&other_key_id),
        },
        TaskViewer {
            user_id: &f.user,
            key_id: None,
        },
    ];
    let before = poll_public_task(&f.pool, &task.id, &viewers, None)
        .await
        .unwrap();
    assert_eq!(
        before.access,
        [
            TaskAccess::Allowed,
            TaskAccess::Missing,
            TaskAccess::Allowed
        ]
    );
    assert!(before.snapshot.is_some());
    let version = before.version.as_ref().expect("task version");

    sqlx::query("UPDATE public.rakazo_runs SET events = '{}'::jsonb WHERE run_id = $1")
        .bind(&task.id)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE api_keys SET enabled = false WHERE id = $1")
        .bind(&key_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let after = poll_public_task(&f.pool, &task.id, &viewers, Some(version))
        .await
        .unwrap();
    assert_eq!(
        after.access,
        [
            TaskAccess::Revoked,
            TaskAccess::Missing,
            TaskAccess::Allowed
        ]
    );
    assert!(after.snapshot.is_none());
    sqlx::query("UPDATE api_keys SET enabled = true WHERE id = $1")
        .bind(&key_id)
        .execute(&f.pool)
        .await
        .unwrap();
    set_run(&f.pool, &task.id, "running", json!([])).await;
    let changed = poll_public_task(&f.pool, &task.id, &viewers, Some(version))
        .await
        .unwrap();
    assert!(changed.snapshot.is_some());
    assert_ne!(before.version, changed.version);
}
