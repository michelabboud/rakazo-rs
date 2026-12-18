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
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None, None, None)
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
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None, None, None)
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
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None, None, None)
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
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None, None, None)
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
        let err = prepare(&RunStore::pg(db.pool.clone()), &refused, None, None, None)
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
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None, None, None)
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

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_model_lock_overrides_the_bot_choice() {
    with_fixture(|db| async move {
        sqlx::query(
            r#"INSERT INTO space_policies ("spaceId","modelProvider","modelId","updatedAt")
               VALUES ($1,'lockprov','lockmodel',$2)"#,
        )
        .bind(&db.space)
        .bind(baseline(0))
        .execute(&db.pool)
        .await
        .unwrap();
        let run = db.run("factslock", &db.thread, &db.owner, "user", 0, "hi").await;
        db.canonical_run(&run, &db.owner, "user", None).await;
        db.user_text(&db.thread, 1, &db.owner, Some(&run.run_id), "hi")
            .await;
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None, None, None)
            .await
            .unwrap();
        assert_eq!(prepared.request.model.provider, "lockprov");
        assert_eq!(prepared.request.model.id, "lockmodel");
        assert_eq!(
            prepared.model_lock,
            Some(("lockprov".to_owned(), "lockmodel".to_owned()))
        );
        sqlx::query(r#"DELETE FROM space_policies WHERE "spaceId"=$1"#)
            .bind(&db.space)
            .execute(&db.pool)
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_teammates_capped_at_40_oldest_first_without_archived() {
    with_fixture(|db| async move {
        let mut ids = Vec::new();
        // One archived bot, oldest of all: never a teammate.
        let archived = db.id("teambot_archived");
        sqlx::query(
            r#"INSERT INTO bots (id,"spaceId","userId",name,description,instructions,color,"createdAt","updatedAt","modelProvider","modelId","archivedAt")
               VALUES ($1,$2,$3,'Gone','x','x','red',$4,$4,'local','test',$4)"#,
        )
        .bind(&archived)
        .bind(&db.space)
        .bind(&db.owner)
        .bind(baseline(1))
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(r#"INSERT INTO threads (id,"spaceId","botId","userId") VALUES ($1,$2,$3,$4)"#)
            .bind(db.id("teamthread_archived"))
            .bind(&db.space)
            .bind(&archived)
            .bind(&db.owner)
            .execute(&db.pool)
            .await
            .unwrap();
        for i in 0..41 {
            let bot = db.id(&format!("teambot{i}"));
            sqlx::query(
                r#"INSERT INTO bots (id,"spaceId","userId",name,description,instructions,color,"createdAt","updatedAt","modelProvider","modelId")
                   VALUES ($1,$2,$3,$4,'x','x','red',$5,$5,'local','test')"#,
            )
            .bind(&bot)
            .bind(&db.space)
            .bind(&db.owner)
            .bind(format!("Mate {i}"))
            .bind(baseline(100 + i))
            .execute(&db.pool)
            .await
            .unwrap();
            sqlx::query(r#"INSERT INTO threads (id,"spaceId","botId","userId") VALUES ($1,$2,$3,$4)"#)
                .bind(db.id(&format!("teamthread{i}")))
                .bind(&db.space)
                .bind(&bot)
                .bind(&db.owner)
                .execute(&db.pool)
                .await
                .unwrap();
            ids.push(bot);
        }

        let run = db.run("factscap", &db.thread, &db.owner, "user", 0, "hi").await;
        db.canonical_run(&run, &db.owner, "user", None).await;
        db.user_text(&db.thread, 1, &db.owner, Some(&run.run_id), "hi")
            .await;
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None, None, None)
            .await
            .unwrap();
        let facts = prepared.facts.as_ref().expect("PG load fills facts");
        assert_eq!(facts.teammates.len(), 40);
        assert!(facts.teammates.contains(&ids[0]));
        assert!(facts.teammates.contains(&ids[39]));
        assert!(!facts.teammates.contains(&ids[40]));
        assert!(!facts.teammates.contains(&archived));
    })
    .await;
}

/// ACC-24 (acceptance 13): the turn-start fill reads
/// the paired list through the gateway and lands the
/// owner, pairing state, and capability flags on facts.
struct ListGateway {
    devices: Result<Vec<rakazo_adapters::paired_computer::DeviceSummary>, String>,
}

impl rakazo_adapters::paired_computer::UserDeviceGateway for ListGateway {
    fn connected<'a>(
        &'a self,
        _user_id: &'a str,
        _device_id: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Option<rakazo_adapters::paired_computer::ConnectedDevice>,
                        String,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move { Ok(None) })
    }

    fn list<'a>(
        &'a self,
        _user_id: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Vec<rakazo_adapters::paired_computer::DeviceSummary>,
                        String,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move { self.devices.clone() })
    }

    fn paired_since<'a>(
        &'a self,
        _user_id: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<chrono::NaiveDateTime>, String>> + Send + 'a>,
    > {
        Box::pin(async move { Ok(None) })
    }

    fn request<'a>(
        &'a self,
        _user_id: &'a str,
        _request: rakazo_adapters::paired_computer::HostComputerRequest,
        _device_id: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        std::pin::Pin<
                            Box<
                                dyn futures_util::Stream<
                                        Item = Result<
                                            serde_json::Value,
                                            rakazo_adapters::paired_computer::ClientError,
                                        >,
                                    > + Send,
                            >,
                        >,
                        rakazo_adapters::paired_computer::ClientError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            Err(rakazo_adapters::paired_computer::ClientError::Offline)
        })
    }
}

fn listed(id: &str, platform: &str, connected: bool, screen_only: bool) -> rakazo_adapters::paired_computer::DeviceSummary {
    rakazo_adapters::paired_computer::DeviceSummary {
        device_id: id.to_owned(),
        name: format!("Computer {id}"),
        platform: Some(platform.to_owned()),
        connected,
        bound: Some(true),
        screen_only,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_facts_user_computer_fill_reads_the_paired_list() {
    with_fixture(|db| async move {
        let run = db
            .run("factsuc", &db.thread, &db.owner, "user", 0, "hi")
            .await;
        db.canonical_run(&run, &db.owner, "user", None).await;
        db.user_text(&db.thread, 1, &db.owner, Some(&run.run_id), "hi")
            .await;

        // A connected Mac desktop: paired, shell and
        // screen capable; the phone grant stays ACC-16's.
        let gateway = ListGateway {
            devices: Ok(vec![listed("dev1", "darwin", true, false)]),
        };
        let prepared = prepare(
            &RunStore::pg(db.pool.clone()),
            &run,
            None,
            Some(&gateway),
            None,
        )
        .await
        .unwrap();
        let facts = prepared.facts.as_ref().expect("PG load fills facts");
        assert_eq!(facts.user_computer_owner.as_deref(), Some(db.owner.as_str()));
        assert_eq!(
            facts.user_computer,
            crate::run_tools::facts::UserComputerState::Paired
        );
        assert!(facts.user_computer_connected);
        assert!(facts.user_computer_shell);
        assert!(facts.user_computer_screen);
        assert!(!facts.phone_app_usage);
        assert!(!facts.owner_computer_routine);

        // No paired computers: unpaired, capability
        // flags off, owner still recorded.
        let gateway = ListGateway { devices: Ok(vec![]) };
        let prepared = prepare(
            &RunStore::pg(db.pool.clone()),
            &run,
            None,
            Some(&gateway),
            None,
        )
        .await
        .unwrap();
        let facts = prepared.facts.as_ref().expect("PG load fills facts");
        assert_eq!(
            facts.user_computer,
            crate::run_tools::facts::UserComputerState::Unpaired
        );
        assert!(!facts.user_computer_connected);
        assert!(!facts.user_computer_shell);
        assert!(!facts.user_computer_screen);
        assert_eq!(facts.user_computer_owner.as_deref(), Some(db.owner.as_str()));

        // A failed paired read degrades to no computer
        // instead of failing the turn.
        let gateway = ListGateway {
            devices: Err("hub down".to_owned()),
        };
        let prepared = prepare(
            &RunStore::pg(db.pool.clone()),
            &run,
            None,
            Some(&gateway),
            None,
        )
        .await
        .unwrap();
        let facts = prepared.facts.as_ref().expect("PG load fills facts");
        assert_eq!(
            facts.user_computer,
            crate::run_tools::facts::UserComputerState::None
        );
        assert!(!facts.user_computer_shell);
        assert!(!facts.user_computer_screen);

        // Without a gateway nothing is paired.
        let prepared = prepare(&RunStore::pg(db.pool.clone()), &run, None, None, None)
            .await
            .unwrap();
        let facts = prepared.facts.as_ref().expect("PG load fills facts");
        assert_eq!(
            facts.user_computer,
            crate::run_tools::facts::UserComputerState::None
        );
        assert_eq!(facts.user_computer_owner.as_deref(), Some(db.owner.as_str()));
    })
    .await;
}
