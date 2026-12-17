use super::*;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_facts_owner_started_user_run() {
    with_fixture(|db| async move {
        let run = db
            .run("factsuser", &db.thread, &db.owner, "user", 0, "hi")
            .await;
        db.canonical_run(&run, &db.owner, "user", None).await;
        db.message(SeedMessage {
            thread: &db.thread,
            seq: 1,
            role: "user",
            author: Some(&db.owner),
            run: Some(&run.run_id),
            blocks: json!([{"kind": "text", "text": "hi"}]),
            nonce: Some("call:xyz:1"),
        })
        .await;
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None)
            .await
            .unwrap();
        let facts = prepared.facts.as_ref().expect("PG load fills facts");
        assert!(facts.owner_started);
        assert!(facts.is_owner_started());
        assert!(!facts.helper_started);
        assert!(facts.voice_call());
        assert_eq!(facts.call_client_nonce.as_deref(), Some("call:xyz:1"));
        assert!(facts.teammates.is_empty());
        assert!(facts.fleet_running);
        assert!(!facts.computer_off);
        assert_eq!(facts.reply_mode, "chat");
        assert_eq!(facts.trigger, "user");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_facts_follow_up_without_user_source_is_not_owner_started() {
    with_fixture(|db| async move {
        let run = db
            .run("factsfollow", &db.thread, &db.owner, "follow_up", 0, "continue")
            .await;
        db.canonical_run(&run, &db.owner, "follow_up", None).await;
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None)
            .await
            .unwrap();
        let facts = prepared.facts.as_ref().expect("PG load fills facts");
        assert!(!facts.owner_started);
        assert!(!facts.is_owner_started());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_facts_routine_watch_note_taints_the_prompt() {
    with_fixture(|db| async move {
        let prompt = "Check the inbox.\n\nThis run was started because something you watch changed (MCP event).\n{}";
        let run = db
            .run("factsroutine", &db.thread, &db.owner, "routine", 0, prompt)
            .await;
        db.canonical_run(&run, &db.owner, "routine", None).await;
        db.user_text(&db.thread, 1, &db.owner, Some(&run.run_id), "start")
            .await;
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None)
            .await
            .unwrap();
        let facts = prepared.facts.as_ref().expect("PG load fills facts");
        assert!(facts.routine_watch_note);
        assert!(facts.task_prompt_is_outside());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_facts_helper_origin_gates_and_refuses_missing_origin() {
    with_fixture(|db| async move {
        let origin = db
            .run("factsorigin", &db.thread, &db.owner, "user", 0, "ask")
            .await;
        db.canonical_run(&origin, &db.owner, "user", None).await;
        let source = db
            .user_text(&db.thread, 1, &db.owner, Some(&origin.run_id), "ask")
            .await;
        sqlx::query(r#"UPDATE runs SET "sourceMessageId"=$2 WHERE id=$1"#)
            .bind(&origin.run_id)
            .bind(&source)
            .execute(&db.pool)
            .await
            .unwrap();

        let run = db
            .run("factshelper", &db.thread, &db.owner, "helper_result", 0, "help")
            .await;
        db.canonical_run(&run, &db.owner, "helper_result", Some(&origin.run_id))
            .await;
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None)
            .await
            .unwrap();
        let facts = prepared.facts.as_ref().expect("PG load fills facts");
        assert!(facts.helper_started);
        assert!(!facts.is_owner_started());
        assert_eq!(prepared.origin_run_id.as_deref(), Some(origin.run_id.as_str()));

        let refused = db
            .run("factsrefused", &db.thread, &db.owner, "helper_result", 0, "help")
            .await;
        db.canonical_run(&refused, &db.owner, "helper_result", Some("missing-origin"))
            .await;
        let err = prepare(&RunStore::pg(db.pool.clone()), &refused, None)
            .await
            .err()
            .expect("missing origin is refused");
        assert_eq!(err.class(), "run_origin_unauthorized");
        assert!(!err.retryable());
        assert_eq!(
            err.to_string(),
            "The originating conversation no longer authorizes this task."
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_facts_teammates_and_labs_come_from_the_space() {
    with_fixture(|db| async move {
        let other = db.id("otherbot");
        let other_thread = db.id("otherthread");
        let now = baseline(0);
        sqlx::query(
            r#"INSERT INTO bots (id,"spaceId","userId",name,description,instructions,color,"updatedAt","modelProvider","modelId")
               VALUES ($1,$2,$3,'Other','Helps out.','Be helpful.','red',$4,'local','test')"#,
        )
        .bind(&other)
        .bind(&db.space)
        .bind(&db.owner)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO threads (id,"spaceId","botId","userId") VALUES ($1,$2,$3,$4)"#,
        )
        .bind(&other_thread)
        .bind(&db.space)
        .bind(&other)
        .bind(&db.owner)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(r#"UPDATE "user" SET labs=ARRAY['mail'] WHERE id=$1"#)
            .bind(&db.owner)
            .execute(&db.pool)
            .await
            .unwrap();

        let run = db.run("factsteams", &db.thread, &db.owner, "user", 0, "hi").await;
        db.canonical_run(&run, &db.owner, "user", None).await;
        db.user_text(&db.thread, 1, &db.owner, Some(&run.run_id), "hi")
            .await;
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None)
            .await
            .unwrap();
        let facts = prepared.facts.as_ref().expect("PG load fills facts");
        assert_eq!(facts.teammates.len(), 1);
        assert!(facts.teammates.contains(&other));
        assert!(!facts.teammates.contains(&db.bot));
        assert!(facts.labs.contains(&"mail".to_string()));
    })
    .await;
}
