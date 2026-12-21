use super::*;
use crate::{
    app::{AppState, router_with_bts},
    rpc_rrsm::RrsmStore,
};

const PIN_LIMIT: i64 = 20; // Thread pin contract.
const WAIT: Duration = Duration::from_secs(15);

async fn wait_for_blocked_write(
    pool: &PgPool,
    holder_pid: i32,
) -> Result<(), tokio::time::error::Elapsed> {
    tokio::time::timeout(WAIT, async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(holder_pid)
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await
}

fn routine_input(bot_id: &str) -> Value {
    json!({
        "botId": bot_id, "name": "Morning", "prompt": "Scheduled report",
        "crons": ["0 9 * * *"], "active": false,
    })
}

fn pg_routines(f: &Fixture) -> RrsmStore {
    RrsmStore::new_seeded().with_pg(
        rakazo_db::RoutineRepository::new(f.pool.clone()),
        f.store.clone(),
    )
}

async fn memory_rpc(
    app: &Router,
    viewer: &Actor,
    procedure: &str,
    data: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/rpc/routines/{procedure}"))
                .method("POST")
                .body(Body::from(json!({"json": data}).to_string()))
                .map(|mut request| {
                    request.extensions_mut().insert(context(viewer));
                    request
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn memory_routine_mutations_follow_owner_and_bot_visibility() {
    let store = Arc::new(InMemoryStore::new());
    let alice = actor("alice", "team");
    let bob = actor("bob", "team");
    store.seed_space("team", "Team", &["alice", "bob"], true);
    let bot = store
        .create_bot(
            &alice,
            &input(json!({"name": "Test", "conversationMode": "shared"})),
        )
        .unwrap();
    let app = router_with_bts(AppState::without_database(), store.clone(), None);
    let (status, body) = memory_rpc(&app, &alice, "create", routine_input(&bot.id)).await;
    assert_eq!(status, StatusCode::OK);
    let routine_id = body["json"]["id"].as_str().unwrap();
    let (status, error) = memory_rpc(
        &app,
        &bob,
        "update",
        json!({"routineId": routine_id, "notify": true}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        error["json"]["message"],
        "Only the routine's owner can change it."
    );
    let (status, body) = memory_rpc(
        &app,
        &bob,
        "update",
        json!({"routineId": routine_id, "active": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["json"]["active"], true);

    let mut trigger = routine_input(&bot.id);
    trigger["githubEnabled"] = json!(true);
    assert_eq!(
        memory_rpc(&app, &bob, "create", trigger).await.0,
        StatusCode::FORBIDDEN
    );
    let (_, body) = memory_rpc(&app, &bob, "create", routine_input(&bot.id)).await;
    let bobs_routine = body["json"]["id"].as_str().unwrap();
    let trigger = json!({"routineId": bobs_routine, "emailSenders": "domain"});
    assert_eq!(
        memory_rpc(&app, &bob, "update", trigger).await.0,
        StatusCode::FORBIDDEN
    );

    let target = json!({"routineId": routine_id});
    for procedure in ["pause", "resume"] {
        assert_eq!(
            memory_rpc(&app, &bob, procedure, target.clone()).await.0,
            StatusCode::OK
        );
    }
    store.archive_bot(&alice, &bot.id).unwrap();
    assert_eq!(
        memory_rpc(&app, &bob, "pause", target.clone()).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        memory_rpc(&app, &bob, "remove", target).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_routine_edits_distinguish_owner_and_member_controls() {
    with_fixture(async |f| {
        let bot = f.bot("shared").await;
        let routines = pg_routines(&f);
        let alice = context(&f.alice);
        let bob = context(&f.bob);
        let a = routines.dispatch_routines_pg(&alice, "create", &routine_input(&bot.id)).await.unwrap();
        let aid = a["id"].as_str().unwrap();
        let b = routines.dispatch_routines_pg(&bob, "create", &routine_input(&bot.id)).await.unwrap();
        let bid = b["id"].as_str().unwrap();

        for (field, value) in [("webhookEnabled", json!(true)), ("githubEnabled", json!(true)), ("emailSenders", json!("domain"))] {
            let mut create = routine_input(&bot.id);
            create[field] = value.clone();
            let error = routines.dispatch_routines_pg(&bob, "create", &create).await.unwrap_err();
            assert_eq!(error.code, "FORBIDDEN");
            assert_eq!(error.message, "Only the bot's creator can add a webhook, GitHub, or email trigger to its routines.");
            let mut update = json!({"routineId": bid});
            update[field] = value;
            let error = routines.dispatch_routines_pg(&bob, "update", &update).await.unwrap_err();
            assert_eq!(error.code, "FORBIDDEN");
            assert_eq!(error.message, "Only the bot's creator can add a webhook, GitHub, or email trigger to its routines.");
        }
        sqlx::query(r#"UPDATE routines SET "emailSenders" = $2 WHERE id = $1"#)
            .bind(bid)
            .bind(json!("domain").to_string())
            .execute(&f.pool)
            .await
            .unwrap();
        let same_trigger = routines.dispatch_routines_pg(&bob, "update", &json!({
            "routineId": bid, "emailSenders": "domain",
        })).await.unwrap();
        assert_eq!(same_trigger["emailSenders"], "domain");
        let error = routines.dispatch_routines_pg(&bob, "update", &json!({
            "routineId": aid, "active": true, "messageProvider": null,
        })).await.unwrap_err();
        assert_eq!(error.code, "FORBIDDEN");
        assert_eq!(error.message, "Only the routine's owner can change it.");
        let repo = rakazo_db::RoutineRepository::new(f.pool.clone());
        let mut tx = f.pool.begin().await.unwrap();
        super::super::lock_membership(&mut tx, &f.bob).await.unwrap().unwrap();
        let (current, _) = repo.lock_for_update(&mut tx, f.bob.space_id.as_str(), aid, f.bob.user_id.as_str())
            .await.unwrap().unwrap();
        let denied = repo.update_visible(&mut tx, &current, f.bob.user_id.as_str(), &rakazo_db::RoutinePatch {
            notify: Some(!current.notify),
            ..Default::default()
        }, current.updated_at_ms).await.unwrap();
        assert!(denied.is_none());
        tx.rollback().await.unwrap();

        let edited = routines.dispatch_routines_pg(&alice, "update", &json!({
            "routineId": aid, "name": "Daily", "webhookEnabled": true,
        })).await.unwrap();
        assert_eq!(edited["webhookEnabled"], true);

        let toggled = routines.dispatch_routines_pg(&bob, "update", &json!({
            "routineId": aid, "active": true,
        })).await.unwrap();
        assert_eq!(toggled["active"], true);
        assert_eq!(toggled["name"], "Daily");
        assert_eq!(toggled["webhookEnabled"], true);
        let target = json!({"routineId": aid});
        for (procedure, active) in [("pause", false), ("resume", true)] {
            let toggled = routines.dispatch_routines_pg(&bob, procedure, &target).await.unwrap();
            assert_eq!(toggled["active"], active);
        }
        assert_eq!(routines.dispatch_routines_pg(&bob, "remove", &target).await.unwrap()["ok"], true);
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_routine_writes_require_membership_and_an_active_bot() {
    with_fixture(async |f| {
        let bot = f.bot("shared").await;
        let routines = pg_routines(&f);
        let owner = context(&f.alice);
        let member = context(&f.bob);
        let created = routines
            .dispatch_routines_pg(&owner, "create", &routine_input(&bot.id))
            .await
            .unwrap();
        let target = json!({"routineId": created["id"]});
        let active = json!({"routineId": created["id"], "active": true});
        let mut hold_routine = f.pool.begin().await.unwrap();
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *hold_routine)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM routines WHERE id = $1 FOR UPDATE")
            .bind(created["id"].as_str().unwrap())
            .fetch_one(&mut *hold_routine)
            .await
            .unwrap();
        let edit = routines.dispatch_routines_pg(&member, "update", &active);
        let inspect = async {
            let blocked = wait_for_blocked_write(&f.pool, holder_pid).await;
            let membership = sqlx::query(
                r#"SELECT id FROM space_members
                WHERE "spaceId" = $1 AND "userId" = $2 FOR UPDATE NOWAIT"#,
            )
            .bind(f.bob.space_id.as_str())
            .bind(f.bob.user_id.as_str())
            .fetch_one(&f.pool)
            .await;
            let bot_lock = sqlx::query("SELECT id FROM bots WHERE id = $1 FOR UPDATE NOWAIT")
                .bind(&bot.id)
                .fetch_one(&f.pool)
                .await;
            hold_routine.rollback().await.unwrap();
            blocked.unwrap();
            for lock_probe in [membership, bot_lock] {
                let error = lock_probe.unwrap_err();
                assert_eq!(
                    error.as_database_error().unwrap().code().as_deref(),
                    Some("55P03")
                );
            }
        };
        let (edited, ()) = tokio::join!(edit, inspect);
        assert_eq!(edited.unwrap()["active"], true);

        f.remove_membership(&f.alice).await;
        for (procedure, data) in [
            ("update", &active),
            ("pause", &target),
            ("resume", &target),
            ("remove", &target),
        ] {
            let error = routines
                .dispatch_routines_pg(&owner, procedure, data)
                .await
                .unwrap_err();
            assert_eq!(error.code, "NOT_FOUND");
        }
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&bot.id)
            .execute(&f.pool)
            .await
            .unwrap();
        for (procedure, data) in [("update", &active), ("pause", &target), ("resume", &target)] {
            let error = routines
                .dispatch_routines_pg(&member, procedure, data)
                .await
                .unwrap_err();
            assert_eq!(error.code, "NOT_FOUND");
        }
        assert_eq!(
            routines
                .dispatch_routines_pg(&member, "remove", &target)
                .await
                .unwrap()["ok"],
            true
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_routine_stop_settles_runs_tasks_attempts_and_delivery() {
    with_fixture(async |f| {
        let bot = f.bot("shared").await;
        let routines = pg_routines(&f);
        let viewer = context(&f.alice);
        let routine = routines.dispatch_routines_pg(&viewer, "create", &routine_input(&bot.id)).await.unwrap();
        let routine_id = routine["id"].as_str().unwrap();
        let mut listener = sqlx::postgres::PgListener::connect_with(&f.pool).await.unwrap();
        listener.listen("rakazo_events").await.unwrap();

        for (status, mirror, cancelled) in [
            ("running", Some("running"), true),
            ("queued", Some("queued"), true),
            ("waiting_input", Some("waiting_input"), true),
            ("waiting_takeover", None, true),
            ("completed", Some("completed"), false),
            // The worker finishes its own copy first.
            ("leased", Some("failed"), false),
        ] {
            let run = routines.dispatch_routines_pg(&viewer, "testRun", &json!({
                "routineId": routine_id, "clientNonce": status,
            })).await.unwrap();
            let run_id = run["runId"].as_str().unwrap();
            let fence = 3_i64;
            let task_id: String = sqlx::query_scalar(r#"UPDATE runs
                SET status = $2, "leaseOwner" = 'worker', "leaseExpiresAt" = now()
                WHERE id = $1 RETURNING "taskId""#)
                .bind(run_id).bind(status).fetch_one(&f.pool).await.unwrap();
            sqlx::query("UPDATE tasks SET status = $2 WHERE id = $1")
                .bind(&task_id).bind(status).execute(&f.pool).await.unwrap();
            sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status) VALUES ($1, $1, $2, $3)"#)
                .bind(run_id).bind(fence as i32).bind(status).execute(&f.pool).await.unwrap();
            if let Some(mirror) = mirror {
                sqlx::query("UPDATE public.rakazo_runs SET status = $2, fence = $3, status_history = jsonb_build_array($2::text) WHERE run_id = $1")
                    .bind(run_id).bind(mirror).bind(fence).execute(&f.pool).await.unwrap();
            } else {
                sqlx::query("DELETE FROM public.rakazo_jobs WHERE key = $1")
                    .bind(format!("run:{run_id}")).execute(&f.pool).await.unwrap();
                sqlx::query("DELETE FROM public.rakazo_runs WHERE run_id = $1")
                    .bind(run_id).execute(&f.pool).await.unwrap();
            }
            let stop = json!({"botId": bot.id, "routineId": routine_id, "runId": run_id});
            for _ in 0..2 {
                assert_eq!(routines.dispatch_routines_pg(&viewer, "stopRun", &stop).await.unwrap()["ok"], true);
            }
            let outcome: (String, bool, bool, String, String, bool) = sqlx::query_as(
                r#"SELECT r.status, r."completedAt" IS NOT NULL,
                   r."leaseOwner" IS NULL AND r."leaseExpiresAt" IS NULL,
                   t.status, a.status, a."finishedAt" IS NOT NULL
                   FROM runs r JOIN tasks t ON t.id = r."taskId" JOIN attempts a ON a."runId" = r.id
                   WHERE r.id = $1"#)
                .bind(run_id).fetch_one(&f.pool).await.unwrap();
            let expected = if cancelled { "cancelled" } else { mirror.unwrap() };
            let settled = cancelled || expected != status;
            let attempt_cancelled = cancelled && status == "running";
            assert_eq!(outcome.0, expected);
            assert_eq!(outcome.1, settled);
            assert_eq!(outcome.2, settled);
            assert_eq!(outcome.3, expected);
            assert_eq!(outcome.4, if attempt_cancelled { "cancelled" } else { status });
            assert_eq!(outcome.5, attempt_cancelled);

            let product: Vec<(i32, Value)> = sqlx::query_as(r#"SELECT seq, payload FROM events
                WHERE "runId" = $1 AND type = 'run.cancelled'"#)
                .bind(run_id).fetch_all(&f.pool).await.unwrap();
            if cancelled {
                assert_eq!(product.len(), 1);
                assert_eq!(product[0].1, json!({}));
                let topic = format!("thread:{}", bot.thread_id);
                let seq = tokio::time::timeout(WAIT, async {
                    loop {
                        let notice = listener.recv().await.unwrap();
                        let event: Value = serde_json::from_str(notice.payload()).unwrap();
                        if event["topic"] == topic {
                            let payload: Value = serde_json::from_str(event["payload"].as_str().unwrap()).unwrap();
                            break payload["cursor"].as_i64().unwrap();
                        }
                    }
                }).await.unwrap();
                assert_eq!(seq, i64::from(product[0].0));
            } else {
                assert!(product.is_empty());
            }
            if mirror.is_some() {
                let row: (String, i64, Value, Value) = sqlx::query_as(
                    "SELECT status, fence, status_history, events FROM public.rakazo_runs WHERE run_id = $1")
                    .bind(run_id).fetch_one(&f.pool).await.unwrap();
                assert_eq!(row.0, expected);
                assert_eq!(row.1, fence + i64::from(cancelled));
                if cancelled {
                    assert_eq!(row.2, json!([status, "cancelled"]));
                    assert_eq!(row.3, json!([{"seq":0,"kind":"cancelled","payload":{"type":"cancelled"}}]));
                    // Every worker write for the old lease is gated by its fence.
                    let stale = sqlx::query("UPDATE public.rakazo_runs SET status = 'completed' WHERE run_id = $1 AND fence = $2")
                        .bind(run_id).bind(fence).execute(&f.pool).await.unwrap();
                    assert_eq!(stale.rows_affected(), 0);
                } else {
                    assert_eq!(row.2, json!([expected]));
                    assert_eq!(row.3, json!([]));
                }
            }
        }
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_remove_bot_and_group_send_finish_in_lock_order() {
    with_fixture(async |f| {
        let first = f.bot("shared").await;
        let second = f.bot("shared").await;
        let group_id = unique_id("group");
        let thread_id = unique_id("group_thread");
        let space = f.alice.space_id.as_str();
        sqlx::query(
            r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "updatedAt")
                       VALUES ($1, $2, $3, 'Shared chat', now())"#,
        )
        .bind(&group_id)
        .bind(space)
        .bind(f.alice.user_id.as_str())
        .execute(&f.pool)
        .await
        .unwrap();
        for bot in [&first, &second] {
            sqlx::query(
                r#"INSERT INTO chat_group_members (id, "groupId", "botId") VALUES ($1, $2, $3)"#,
            )
            .bind(unique_id("group_member"))
            .bind(&group_id)
            .bind(&bot.id)
            .execute(&f.pool)
            .await
            .unwrap();
        }
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "userId", "groupId") VALUES ($1, $2, $3, $4)"#,
        )
        .bind(&thread_id)
        .bind(space)
        .bind(f.alice.user_id.as_str())
        .bind(&group_id)
        .execute(&f.pool)
        .await
        .unwrap();

        let mut holder = f.pool.begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM chat_groups WHERE id = $1 FOR SHARE")
            .bind(&group_id)
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        let remove = async {
            f.store
                .remove_bot(&f.alice, &input(json!({"botId": first.id})))
                .await
        };
        let send = async {
            // Wait for the delete transaction to reach the held group before sending.
            let waiting = wait_for_blocked_write(&f.pool, pid).await;
            let thread_lock =
                sqlx::query("SELECT id FROM threads WHERE id = $1 FOR NO KEY UPDATE NOWAIT")
                    .bind(&thread_id)
                    .fetch_one(&mut *holder)
                    .await;
            let message = input(json!({"groupId": group_id, "text": "Test message"}));
            let send = f.store.send_message_detailed(&f.bob, &message);
            let (sent, released) = tokio::join!(send, holder.rollback());
            released.unwrap();
            waiting.unwrap();
            thread_lock.unwrap();
            sent
        };
        let (removed, sent) =
            tokio::time::timeout(WAIT + WAIT, async { tokio::join!(remove, send) })
                .await
                .unwrap();
        assert_eq!(removed.unwrap().removed_group_ids.unwrap(), [group_id]);
        assert!(matches!(sent, Ok(_) | Err(PgStoreError::NotFound)));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pins_list_and_count_readable_messages() {
    with_fixture(async |f| {
        let bot = f.bot("shared").await;
        let store = Threads2Store::new().with_pg(f.store.clone());
        sqlx::query(r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "pinnedAt", "searchTokens")
            SELECT $1 || n, $1, n, 'user', CASE n WHEN 1 THEN '[{"$sealed":false}]'::jsonb
                WHEN 2 THEN '{}'::jsonb ELSE '[{"kind":"text","text":"Test pin"}]'::jsonb END,
                CASE WHEN n <= $2 THEN now() END, ARRAY[]::int[]
            FROM generate_series(1, $2::int + 3) n"#)
            .bind(&bot.thread_id).bind(PIN_LIMIT as i32).execute(&f.pool).await.unwrap();
        let target = input(json!({"botId": bot.id}));
        assert_eq!(store.pg_thread_pins(&f.alice, &target).await.unwrap().len() as i64, PIN_LIMIT - 2);
        for offset in 1..=3 {
            let pin = input(json!({
                "botId": bot.id, "messageId": format!("{}{}", bot.thread_id, PIN_LIMIT + offset), "pinned": true,
            }));
            let outcome = store.pg_thread_set_pin(&f.alice, &pin).await;
            if offset == 3 {
                assert!(matches!(outcome, Err(StoreError::Conflict(_))));
            } else {
                outcome.unwrap();
            }
        }
        assert_eq!(store.pg_thread_pins(&f.alice, &target).await.unwrap().len() as i64, PIN_LIMIT);

        // This server has no key for the message now. Its pin is not a free slot.
        let locked = format!("{}{}", bot.thread_id, PIN_LIMIT);
        sqlx::query("UPDATE messages SET blocks = $2 WHERE id = $1")
            .bind(&locked).bind(json!([{"$sealed": "rkz1:missing:invalid"}]))
            .execute(&f.pool).await.unwrap();
        let pin = input(json!({
            "botId": bot.id, "messageId": format!("{}{}", bot.thread_id, PIN_LIMIT + 3), "pinned": true,
        }));
        assert!(matches!(store.pg_thread_set_pin(&f.alice, &pin).await, Err(StoreError::Conflict(_))));
        assert_eq!(store.pg_thread_pins(&f.alice, &target).await.unwrap().len() as i64, PIN_LIMIT - 1);
        let pinned: bool = sqlx::query_scalar(r#"SELECT "pinnedAt" IS NOT NULL FROM messages WHERE id = $1"#)
            .bind(&locked).fetch_one(&f.pool).await.unwrap();
        assert!(pinned);
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_event_replay_advances_past_unreadable_payloads() {
    use crate::threads_stream::{EventSource, SubscribeError};
    use rakazo_auth::{
        content_crypto::ContentLocation,
        content_rows::{ContentKeyRing, seal_event_payload},
    };

    with_fixture(async |f| {
        let bot = f.bot("shared").await;
        let first = f.send(&f.alice, &bot.id, "Test message").await;
        let corrupt_id = unique_id("event");
        let corrupt_seq: i32 = sqlx::query_scalar(r#"INSERT INTO events (id, "spaceId", "botId", "threadId", seq, type, payload)
           SELECT $1, $2, $3, $4, "nextEventSeq", 'thread.meta', $5 FROM threads WHERE id = $4 RETURNING seq"#)
            .bind(&corrupt_id).bind(f.alice.space_id.as_str()).bind(&bot.id)
            .bind(&first.thread_id).bind(json!({"$sealed": false})).fetch_one(&f.pool).await.unwrap();

        let source = PgEventSource::new(f.pool.clone(), Arc::new(rakazo_db::realtime::Realtime::new(f.pool.clone())), None);
        let batch = source.events_after(Some(&f.alice), &first.thread_id, -1).await.unwrap();
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].payload["messageId"], first.id);
        assert_eq!(batch.scanned_through, i64::from(corrupt_seq));

        let second = f.send(&f.alice, &bot.id, "Second test message").await;
        let batch = source.events_after(Some(&f.alice), &first.thread_id, batch.scanned_through).await.unwrap();
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].payload["messageId"], second.id);

        let ring = Arc::new(ContentKeyRing::from_env(&|name|
            (name == "ENCRYPTION_KEY").then(|| "51".repeat(32))).unwrap());
        let space = f.alice.space_id.as_str();
        let (key, master, wrapped) = ring.mint_space_key(&unique_id("key"), space, 1);
        let sealed = seal_event_payload(&key, &ContentLocation {
            table: "events".into(), column: "payload".into(), row_id: corrupt_id.clone(),
            owner: first.thread_id.clone(),
        }, &json!({"text": "Fixture payload"}));
        sqlx::query("UPDATE events SET payload = $2 WHERE id = $1")
            .bind(corrupt_id).bind(sealed).execute(&f.pool).await.unwrap();
        let source_with = |digits: &str| {
            let reader = ContentKeyRing::from_env(&|name|
                (name == "ENCRYPTION_KEY").then(|| digits.repeat(32))).unwrap();
            PgEventSource::new(f.pool.clone(), Arc::new(rakazo_db::realtime::Realtime::new(f.pool.clone())), Some(Arc::new(reader)))
        };
        // A key that no longer exists will not come back.
        let batch = source_with("51").events_after(Some(&f.alice), &first.thread_id, -1).await.unwrap();
        assert_eq!(batch.events.len(), 2);
        sqlx::query(r#"INSERT INTO space_keys (id, "spaceId", version, "masterKeyId", "wrappedKey")
                       VALUES ($1, $2, 1, $3, $4)"#)
            .bind(&key.id).bind(space).bind(master).bind(wrapped).execute(&f.pool).await.unwrap();
        assert!(matches!(
            source_with("52").events_after(Some(&f.alice), &first.thread_id, -1).await,
            Err(SubscribeError::StorageUnavailable)
        ));
        assert!(matches!(
            source.events_after(Some(&f.alice), &first.thread_id, -1).await,
            Err(SubscribeError::StorageUnavailable)
        ));
        let response = subscribe(f.subscribe_router(&f.alice), &first.thread_id).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[axum::http::header::RETRY_AFTER], "5");
    }).await;
}
