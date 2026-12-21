mod regressions;
mod related;

use std::{panic::AssertUnwindSafe, sync::Arc, time::Duration};

use axum::{
    Extension, Router,
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use futures_util::{FutureExt, StreamExt};
use rakazo_contracts::{
    ids::{Actor, Id},
    threads::ThreadMessage,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::{
    app::store_thread_resolver,
    auth_guard::ActorContext,
    pg_test_schema::with_schema,
    rpc_threads2::{StoreError, Threads2Store},
    store::InMemoryStore,
    store_pg::{PgStore, PgStoreError, unique_id},
    threads_stream::{PgEventSource, ThreadsStreamState, threads_subscribe_router},
};

struct Fixture {
    pool: PgPool,
    store: Arc<PgStore>,
    alice: Actor,
    bob: Actor,
    outsider: Actor,
    former: Actor,
}

fn actor(user_id: &str, space_id: &str) -> Actor {
    Actor {
        user_id: Id::new(user_id).unwrap(),
        space_id: Id::new(space_id).unwrap(),
        email: format!("{user_id}@example.test"),
        is_deployment_owner: false,
    }
}

fn context(actor: &Actor) -> ActorContext {
    ActorContext {
        actor: actor.clone(),
        session_id: None,
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    }
}

fn input<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("test input has the procedure's shape")
}

async fn with_fixture(run: impl AsyncFnOnce(Fixture)) {
    with_schema(async |pool| {
        let space = unique_id("conversation_space");
        for id in [&space, &format!("{space}_other")] {
            sqlx::query(r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
                .bind(id.as_str())
                .execute(&pool)
                .await
                .unwrap();
        }
        for id in [&space, &format!("{space}_other")] {
            sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $1, $1)"#)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        let fixture = Fixture {
            store: Arc::new(PgStore::new(pool.clone()).with_content_ring(None)),
            pool: pool.clone(),
            alice: actor("alice", &space),
            bob: actor("bob", &space),
            outsider: actor("outsider", &format!("{space}_other")),
            former: actor("former", &space),
        };
        for viewer in [&fixture.alice, &fixture.bob, &fixture.outsider, &fixture.former] {
            sqlx::query(r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1, $1, $2, now())"#)
                .bind(viewer.user_id.as_str())
                .bind(&viewer.email)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#,
            )
            .bind(format!("member-{}", viewer.user_id.as_str()))
            .bind(viewer.space_id.as_str())
            .bind(viewer.user_id.as_str())
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt")
                   VALUES ($1, $2, $2, $1, now())"#,
            )
            .bind(viewer.user_id.as_str())
            .bind(viewer.space_id.as_str())
            .execute(&pool)
            .await
            .unwrap();
        }
        fixture.remove_membership(&fixture.former).await;
        rakazo_db::public_tasks::ensure_run_schema(&pool).await.unwrap();
        sqlx::raw_sql(rakazo_db::CREATE_JOBS_TABLE_SQL).execute(&pool).await.unwrap();
        let result = AssertUnwindSafe(run(fixture)).catch_unwind().await;
        sqlx::query(
            "DELETE FROM public.rakazo_jobs
             WHERE key IN (SELECT 'run:' || run_id FROM public.rakazo_runs WHERE space_id = $1)",
        )
        .bind(&space)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM public.rakazo_runs WHERE space_id = $1")
            .bind(&space)
            .execute(&pool)
            .await
            .unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

impl Fixture {
    async fn remove_membership(&self, actor: &Actor) {
        sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#)
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn bot(&self, mode: &str) -> rakazo_contracts::bots::Bot {
        self.store
            .create_bot(
                &self.alice,
                &input(json!({"name": "Test bot", "conversationMode": mode})),
            )
            .await
            .unwrap()
    }

    async fn send(&self, actor: &Actor, bot_id: &str, text: &str) -> ThreadMessage {
        let (receipt, message) = self
            .store
            .send_message_detailed(actor, &input(json!({"botId": bot_id, "text": text})))
            .await
            .unwrap();
        let message = message.expect("send appended a message");
        let run_scope: (String, String) =
            sqlx::query_as("SELECT thread_id, user_id FROM public.rakazo_runs WHERE run_id = $1")
                .bind(receipt.run_id)
                .fetch_one(&self.pool)
                .await
                .unwrap();
        assert_eq!(
            run_scope,
            (message.thread_id.clone(), actor.user_id.to_string())
        );
        message
    }

    async fn direct(&self, viewer: &Actor, thread_id: &str) -> Option<(String, String, String)> {
        self.store
            .resolve_subscribe_thread(viewer, None, None, Some(thread_id))
            .await
            .unwrap()
    }

    fn subscribe_router(&self, viewer: &Actor) -> Router {
        let mut state = ThreadsStreamState::new(Arc::new(PgEventSource::new(
            self.pool.clone(),
            Arc::new(rakazo_db::realtime::Realtime::new(self.pool.clone())),
            None,
        )))
        .with_session_recheck_interval(Duration::ZERO)
        .with_heartbeat_interval(Duration::from_millis(20));
        state.resolve_thread =
            store_thread_resolver(Arc::new(InMemoryStore::new()), Some(self.store.clone()));
        threads_subscribe_router(state).layer(Extension(context(viewer)))
    }
}

#[track_caller]
fn missing<T>(result: Result<T, PgStoreError>) {
    assert!(matches!(result, Err(PgStoreError::NotFound)));
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_threads_follow_current_mode_and_membership() {
    with_fixture(async |f| {
        let shared = f.bot("shared").await;
        let private = f.bot("private").await;
        let switched = f.bot("shared").await;
        let archived = f.bot("shared").await;
        let common = f.send(&f.alice, &shared.id, "commonfixture").await;
        let own = f.send(&f.alice, &private.id, "privatefixture").await;
        let old = f.send(&f.alice, &switched.id, "priorfixture").await;
        let history = f.send(&f.alice, &archived.id, "archivefixture").await;
        let peer = f.send(&f.bob, &private.id, "peerfixture").await;
        assert_ne!(own.thread_id, peer.thread_id);
        assert_eq!(
            f.store
                .get_bot(&f.alice, &private.id)
                .await
                .unwrap()
                .thread_id,
            own.thread_id
        );
        let roster = f.store.list_bots(&f.bob).await.unwrap();
        let peer_bot = roster.iter().find(|bot| bot.id == private.id).unwrap();
        assert_eq!(peer_bot.thread_id, peer.thread_id);
        assert_eq!(peer_bot.preview, "peerfixture");
        assert!(f.store.list_bots(&f.former).await.unwrap().is_empty());

        let page = f
            .store
            .thread_messages(
                &f.bob,
                &input(json!({"botId": shared.id, "around": {"messageId": common.id}})),
            )
            .await
            .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert!(page.covered_through_seq.is_some());
        let page = f
            .store
            .thread_messages(
                &f.bob,
                &input(json!({"botId": private.id, "around": {"messageId": own.id}})),
            )
            .await
            .unwrap();
        let no_anchor = f
            .store
            .thread_messages(
                &f.bob,
                &input(json!({"botId": private.id, "around": {"messageId": "missing"}})),
            )
            .await
            .unwrap();
        assert_eq!(page.messages[0].id, peer.id);
        assert_eq!(page.covered_through_seq, no_anchor.covered_through_seq);

        f.store
            .mark_unread(
                &f.alice,
                &input(json!({"botId": private.id, "messageId": own.id})),
            )
            .await
            .unwrap();
        f.store
            .mark_read(&f.alice, &input(json!({"botId": private.id})))
            .await
            .unwrap();
        for message_id in [&own.id, "missing"] {
            missing(
                f.store
                    .mark_unread(
                        &f.bob,
                        &input(json!({"botId": private.id, "messageId": message_id})),
                    )
                    .await,
            );
        }

        f.store
            .update_bot(
                &f.alice,
                &input(json!({"botId": switched.id, "conversationMode": "private"})),
            )
            .await
            .unwrap();
        let new = f.send(&f.bob, &switched.id, "newfixture").await;
        assert_ne!(new.thread_id, old.thread_id);
        assert!(f.direct(&f.alice, &old.thread_id).await.is_none());
        assert!(f.direct(&f.alice, &new.thread_id).await.is_none());
        assert_eq!(
            f.store
                .resolve_subscribe_thread(&f.bob, Some(&switched.id), None, None)
                .await
                .unwrap()
                .unwrap()
                .0,
            new.thread_id,
        );
        for expected in [&old.thread_id, "missing"] {
            assert!(matches!(
                f.store
                    .send_message_detailed(
                        &f.bob,
                        &input(json!({
                            "botId": switched.id, "text": "synthetic", "expectedThreadId": expected,
                        }))
                    )
                    .await,
                Err(PgStoreError::ChatMoved)
            ));
        }
        assert!(
            f.store
                .search_thread_messages(&f.alice, "priorfixture")
                .await
                .unwrap()
                .is_empty()
        );

        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&archived.id)
            .execute(&f.pool)
            .await
            .unwrap();
        missing(f.store.get_bot(&f.alice, &archived.id).await);
        missing(
            f.store
                .send_message_detailed(
                    &f.alice,
                    &input(json!({"botId": archived.id, "text": "synthetic"})),
                )
                .await,
        );
        let page = f
            .store
            .thread_messages(&f.bob, &input(json!({"botId": archived.id})))
            .await
            .unwrap();
        assert_eq!(page.messages[0].id, history.id);
        assert!(f.direct(&f.bob, &history.thread_id).await.is_none());
        assert!(
            f.store
                .search_thread_messages(&f.bob, "archivefixture")
                .await
                .unwrap()
                .is_empty()
        );

        for viewer in [&f.outsider, &f.former] {
            for bot_id in [&shared.id, &private.id, &archived.id, "missing"] {
                missing(f.store.get_bot(viewer, bot_id).await);
                missing(
                    f.store
                        .thread_messages(viewer, &input(json!({"botId": bot_id})))
                        .await,
                );
                missing(
                    f.store
                        .mark_read(viewer, &input(json!({"botId": bot_id})))
                        .await,
                );
                missing(
                    f.store
                        .mark_unread(viewer, &input(json!({"botId": bot_id})))
                        .await,
                );
                missing(
                    f.store
                        .send_message_detailed(
                            viewer,
                            &input(json!({"botId": bot_id, "text": "synthetic"})),
                        )
                        .await,
                );
                assert!(
                    f.store
                        .resolve_subscribe_thread(viewer, Some(bot_id), None, None)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            assert!(f.direct(viewer, &common.thread_id).await.is_none());
            assert!(
                f.store
                    .search_thread_messages(viewer, "commonfixture")
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        assert_eq!(
            f.store
                .search_thread_messages(&f.bob, "commonfixture")
                .await
                .unwrap()[0]
                .message_id
                .as_deref(),
            Some(common.id.as_str())
        );
        assert!(
            f.store
                .search_thread_messages(&f.bob, "privatefixture")
                .await
                .unwrap()
                .is_empty()
        );
        let hit = &f
            .store
            .search_thread_messages(&f.alice, "privatefixture")
            .await
            .unwrap()[0];
        assert_eq!(hit.message_id.as_deref(), Some(own.id.as_str()));
        assert_eq!(hit.bot_id.as_deref(), Some(private.id.as_str()));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pins_stay_in_the_visible_chat() {
    with_fixture(async |f| {
        let bot = f.bot("private").await;
        let archived = f.bot("shared").await;
        let message = f.send(&f.alice, &bot.id, "pinfixture").await;
        let history = f.send(&f.alice, &archived.id, "historyfixture").await;
        let store = Threads2Store::new().with_pg(f.store.clone());
        for (bot_id, message_id) in [(&bot.id, &message.id), (&archived.id, &history.id)] {
            store
                .pg_thread_set_pin(
                    &f.alice,
                    &input(json!({
                        "botId": bot_id, "messageId": message_id, "pinned": true,
                    })),
                )
                .await
                .unwrap();
        }
        let pins = store
            .pg_thread_pins(&f.alice, &input(json!({"botId": bot.id})))
            .await
            .unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].message_id.as_str(), message.id);
        assert!(
            store
                .pg_thread_pins(&f.bob, &input(json!({"botId": bot.id})))
                .await
                .unwrap()
                .is_empty()
        );

        for message_id in [&message.id, "missing"] {
            let pin = input(json!({"botId": bot.id, "messageId": message_id, "pinned": true}));
            assert!(matches!(
                store.pg_thread_set_pin(&f.bob, &pin).await,
                Err(StoreError::NotFound)
            ));
            let unpin = input(json!({"botId": bot.id, "messageId": message_id, "pinned": false}));
            store.pg_thread_set_pin(&f.bob, &unpin).await.unwrap();
        }
        assert_eq!(
            store
                .pg_thread_pins(&f.alice, &input(json!({"botId": bot.id})))
                .await
                .unwrap()
                .len(),
            1
        );

        for viewer in [&f.outsider, &f.former] {
            for bot_id in [&bot.id, "missing"] {
                assert!(matches!(
                    store
                        .pg_thread_pins(viewer, &input(json!({"botId": bot_id})))
                        .await,
                    Err(StoreError::NotFound)
                ));
                for pinned in [false, true] {
                    let pin =
                        input(json!({"botId": bot_id, "messageId": message.id, "pinned": pinned}));
                    assert!(matches!(
                        store.pg_thread_set_pin(viewer, &pin).await,
                        Err(StoreError::NotFound)
                    ));
                }
            }
        }
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&archived.id)
            .execute(&f.pool)
            .await
            .unwrap();
        assert_eq!(
            store
                .pg_thread_pins(&f.bob, &input(json!({"botId": archived.id})))
                .await
                .unwrap()
                .len(),
            1
        );
        let unpin = input(json!({"botId": archived.id, "messageId": history.id, "pinned": false}));
        assert!(matches!(
            store.pg_thread_set_pin(&f.bob, &unpin).await,
            Err(StoreError::NotFound)
        ));
    })
    .await;
}

async fn subscribe(app: Router, thread: &str) -> Response {
    app.oneshot(
        Request::builder()
            .method("POST")
            .uri("/rpc/threads/subscribe")
            .header("content-type", "application/json")
            .body(Body::from(json!({"threadId": thread}).to_string()))
            .unwrap(),
    )
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_subscribe_rechecks_the_chats_audience() {
    with_fixture(async |f| {
        let bot = f.bot("shared").await;
        let message = f.send(&f.alice, &bot.id, "eventfixture").await;
        let private = f.bot("private").await;
        let own = f.send(&f.alice, &private.id, "ownstreamfixture").await;
        let outside = f.bot("shared").await;
        let delivery = f.send(&f.alice, &outside.id, "outsidefixture").await;
        sqlx::query(
            r#"INSERT INTO external_conversations
               (id, provider, "workspaceId", "externalKey", "conversationId", "spaceId", "botId", "userId", "updatedAt")
               VALUES ('outside-chat', 'test', 'ws', 'outside-chat', 'outside-chat', $1, $2, $3, now())"#,
        )
        .bind(f.alice.space_id.as_str())
        .bind(&outside.id)
        .bind(f.alice.user_id.as_str())
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            r#"UPDATE threads SET "externalConversationId" = 'outside-chat', "botId" = NULL WHERE id = $1"#,
        )
        .bind(&delivery.thread_id)
        .execute(&f.pool)
        .await
        .unwrap();

        let app = f.subscribe_router(&f.bob);
        for thread in [
            own.thread_id.as_str(),
            delivery.thread_id.as_str(),
            "missing",
        ] {
            assert_eq!(
                subscribe(app.clone(), thread).await.status(),
                StatusCode::NOT_FOUND
            );
        }
        assert!(
            f.store
                .search_thread_messages(&f.alice, "outsidefixture")
                .await
                .unwrap()
                .is_empty()
        );
        missing(
            f.store
                .thread_messages(&f.alice, &input(json!({"botId": outside.id})))
                .await,
        );
        missing(
            f.store
                .send_message_detailed(
                    &f.alice,
                    &input(json!({"botId": outside.id, "text": "synthetic"})),
                )
                .await,
        );
        assert_eq!(
            subscribe(f.subscribe_router(&f.alice), &own.thread_id)
                .await
                .status(),
            StatusCode::OK
        );

        let response = subscribe(app, &message.thread_id).await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        let first = body.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&first).contains("thread.message.created"));
        f.remove_membership(&f.bob).await;
        f.send(&f.alice, &bot.id, "postmembershipfixture").await;
        let next = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .unwrap();
        assert!(next.is_none());

        let response = subscribe(f.subscribe_router(&f.alice), &message.thread_id).await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        assert!(body.next().await.unwrap().is_ok());
        f.store
            .update_bot(
                &f.alice,
                &input(json!({"botId": bot.id, "conversationMode": "private"})),
            )
            .await
            .unwrap();
        let next = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .unwrap();
        assert!(next.is_none());
    })
    .await;
}

#[tokio::test]
async fn memory_stream_and_pins_use_the_served_chat() {
    use crate::threads_stream::InMemoryEventSource;
    use rakazo_contracts::threads_events::ProductEventType;
    let store = Arc::new(InMemoryStore::new());
    let alice = actor("alice", "team");
    let bob = actor("bob", "team");
    store.seed_space("team", "Team", &["alice", "bob"], false);
    let bot = store
        .create_bot(&alice, &input(json!({"name": "Bot"})))
        .unwrap();
    let message = store
        .send_message_detailed(
            &alice,
            &input(json!({"botId": bot.id, "text": "synthetic"})),
        )
        .unwrap()
        .1
        .unwrap();
    let pins = Threads2Store::new().with_memory(store.clone());
    pins.thread_set_pin(
        &bob,
        &input(json!({"botId": bot.id, "messageId": message.id, "pinned": true})),
    )
    .unwrap();
    assert_eq!(
        pins.thread_pins(&alice, &input(json!({"botId": bot.id})))
            .unwrap()
            .len(),
        1
    );

    let source = Arc::new(InMemoryEventSource::new());
    let event = rakazo_contracts::threads_events::ProductEvent {
        id: "event".into(),
        space_id: "team".into(),
        thread_id: bot.thread_id.clone(),
        bot_id: bot.id.clone(),
        seq: 0,
        type_: ProductEventType::ThreadMessageCreated,
        run_id: None,
        created_at: message.created_at,
        payload: json!({"messageId": message.id}),
    };
    source.publish(event.clone()).await;
    let mut state =
        ThreadsStreamState::new(source.clone()).with_session_recheck_interval(Duration::ZERO);
    state.resolve_thread = store_thread_resolver(store.clone(), None);
    let app = threads_subscribe_router(state).layer(Extension(context(&bob)));
    let response = subscribe(app, &bot.thread_id).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    assert!(body.next().await.unwrap().is_ok());

    store
        .update_bot(
            &alice,
            &input(json!({"botId": bot.id, "conversationMode": "private"})),
        )
        .unwrap();
    source
        .publish(rakazo_contracts::threads_events::ProductEvent { seq: 1, ..event })
        .await;
    let next = tokio::time::timeout(Duration::from_secs(5), body.next())
        .await
        .unwrap();
    assert!(next.is_none());
    assert!(
        pins.thread_pins(&alice, &input(json!({"botId": bot.id})))
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        pins.thread_set_pin(
            &bob,
            &input(json!({"botId": bot.id, "messageId": message.id, "pinned": true}))
        ),
        Err(StoreError::NotFound)
    ));
}

#[tokio::test]
async fn subscribe_replay_storage_outage_is_retryable() {
    use crate::threads_stream::ResolvedThread;
    let pool = sqlx::PgPool::connect_lazy("postgresql://localhost/replay_outage_fixture").unwrap();
    pool.close().await;
    let mut state = ThreadsStreamState::new(Arc::new(PgEventSource::new(pool.clone(), Arc::new(rakazo_db::realtime::Realtime::new(pool.clone())), None)));
    state.resolve_thread = Arc::new(|_, _| {
        Box::pin(async {
            Ok(Some(ResolvedThread {
                thread_id: "thread".into(),
                bot_id: "bot".into(),
                space_id: "team".into(),
            }))
        })
    });
    let app = threads_subscribe_router(state).layer(Extension(context(&actor("alice", "team"))));
    let response = subscribe(app, "thread").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[axum::http::header::RETRY_AFTER], "5");
}
