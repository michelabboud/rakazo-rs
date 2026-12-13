use super::*;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_mutations_require_current_authority() {
    with_fixture(async |f| {
        let shared = f.bot("shared").await;
        let private = f.bot("private").await;
        f.store
            .update_bot(
                &f.bob,
                &input(json!({"botId": shared.id, "name": "Common"})),
            )
            .await
            .unwrap();
        let forbidden = |error: PgStoreError, message: &str| {
            assert_eq!(error.to_string(), format!("forbidden: {message}"));
        };
        let rename = |bot_id: &str| input(json!({"botId": bot_id, "name": "Other"}));
        forbidden(
            f.store.update_bot(&f.bob, &rename(&private.id)).await.unwrap_err(),
            crate::store::BOT_SETTINGS_FORBIDDEN,
        );
        forbidden(
            f.store
                .set_bot_computer(&f.bob, &private.id, rakazo_contracts::ids::ComputerMode::Team)
                .await
                .unwrap_err(),
            crate::store::BOT_SETTINGS_FORBIDDEN,
        );
        for bot_id in [&private.id, &shared.id] {
            forbidden(
                f.store
                    .remove_bot(&f.bob, &input(json!({"botId": bot_id})))
                    .await
                    .unwrap_err(),
                crate::store::SPACE_OWNER_REQUIRED,
            );
        }
        missing(f.store.update_bot(&f.bob, &rename("missing")).await);
        missing(
            f.store
                .remove_bot(&f.bob, &input(json!({"botId": "missing"})))
                .await,
        );
        forbidden(
            f.store
                .update_bot(
                    &f.bob,
                    &input(json!({"botId": shared.id, "conversationMode": "private"})),
                )
                .await
                .unwrap_err(),
            crate::store::BOT_MODE_FORBIDDEN,
        );
        missing(
            f.store
                .create_bot(&f.former, &input(json!({"name": "Bot"})))
                .await,
        );
        for viewer in [&f.outsider, &f.former] {
            missing(
                f.store
                    .update_bot(viewer, &input(json!({"botId": shared.id, "name": "Other"})))
                    .await,
            );
            missing(
                f.store
                    .reorder_bots(viewer, &input(json!({"botIds": [shared.id, private.id]})))
                    .await,
            );
            missing(
                f.store
                    .remove_bot(viewer, &input(json!({"botId": shared.id})))
                    .await,
            );
            missing(
                f.store
                    .set_bot_computer(
                        viewer,
                        &shared.id,
                        rakazo_contracts::ids::ComputerMode::Team,
                    )
                    .await,
            );
        }
        f.store
            .reorder_bots(&f.alice, &input(json!({"botIds": [private.id, shared.id]})))
            .await
            .unwrap();
        f.store
            .set_bot_computer(
                &f.alice,
                &shared.id,
                rakazo_contracts::ids::ComputerMode::Team,
            )
            .await
            .unwrap();
        let bob_thread = f
            .store
            .get_bot(&f.bob, &private.id)
            .await
            .unwrap()
            .thread_id;
        f.store
            .remove_bot(&f.alice, &input(json!({"botId": private.id})))
            .await
            .unwrap();
        let remaining: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM threads WHERE id = $1 OR id = $2)")
                .bind(private.thread_id)
                .bind(bob_thread)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert!(!remaining);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_routine_runs_respect_the_thread_member() {
    with_fixture(async |f| {
        use crate::rpc_rrsm::RrsmStore;
        let bot = f.bot("private").await;
        let routines = RrsmStore::new_seeded().with_pg(
            rakazo_db::RoutineRepository::new(f.pool.clone()),
            f.store.clone(),
        );
        let created = routines
            .dispatch_routines_pg(
                &context(&f.alice),
                "create",
                &json!({
                    "botId": bot.id, "name": "Morning", "prompt": "Synthetic routine",
                    "crons": ["0 9 * * *"], "timezone": "UTC", "active": false,
                }),
            )
            .await
            .unwrap();
        let routine_id = created["id"].as_str().unwrap();
        let request = json!({"routineId": routine_id, "clientNonce": "run-once"});
        let run = routines
            .dispatch_routines_pg(&context(&f.alice), "testRun", &request)
            .await
            .unwrap();
        assert_eq!(
            run,
            routines
                .dispatch_routines_pg(&context(&f.alice), "testRun", &request)
                .await
                .unwrap()
        );
        let run_id = run["runId"].as_str().unwrap();
        let stored_thread: String =
            sqlx::query_scalar(r#"SELECT "threadId" FROM runs WHERE id = $1"#)
                .bind(run_id)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(stored_thread, bot.thread_id);

        let history = json!({"routineId": routine_id});
        let list = json!({"botId": bot.id, "includeActiveRuns": true});
        let mentions = json!({"botIds": [bot.id, "missing"]});
        let stop = json!({"botId": bot.id, "routineId": routine_id, "runId": run_id});
        let found = routines
            .dispatch_routines_pg(&context(&f.alice), "list", &list)
            .await
            .unwrap();
        assert_eq!(found[0]["activeRunId"], run_id);
        let output = routines
            .dispatch_routines_pg(&context(&f.alice), "history", &history)
            .await
            .unwrap();
        assert_eq!(output["runs"][0]["id"], run_id);
        let output = routines
            .dispatch_routines_pg(&context(&f.alice), "listForMentions", &mentions)
            .await
            .unwrap();
        assert_eq!(output[0]["routines"][0]["id"], routine_id);

        for viewer in [&f.bob, &f.outsider, &f.former] {
            for procedure in ["history", "testRun"] {
                let actual = routines
                    .dispatch_routines_pg(&context(viewer), procedure, &request)
                    .await
                    .unwrap_err();
                let unknown = routines
                    .dispatch_routines_pg(
                        &context(viewer),
                        procedure,
                        &json!({"routineId": "missing", "clientNonce": "run-once"}),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(
                    (actual.status, actual.message),
                    (unknown.status, unknown.message)
                );
            }
            let actual = routines
                .dispatch_routines_pg(&context(viewer), "stopRun", &stop)
                .await;
            if viewer.user_id == f.bob.user_id {
                let unknown = routines
                    .dispatch_routines_pg(
                        &context(viewer),
                        "stopRun",
                        &json!({"botId": bot.id, "routineId": routine_id, "runId": "missing"}),
                    )
                    .await
                    .unwrap();
                assert_eq!(actual.unwrap(), unknown);
                assert_eq!(
                    routines
                        .dispatch_routines_pg(&context(viewer), "list", &list)
                        .await
                        .unwrap(),
                    json!([])
                );
                let output = routines
                    .dispatch_routines_pg(&context(viewer), "listForMentions", &mentions)
                    .await
                    .unwrap();
                assert_eq!(output[0]["routines"], json!([]));
            } else {
                assert_eq!(actual.unwrap_err().status, 404);
                assert_eq!(
                    routines
                        .dispatch_routines_pg(&context(viewer), "list", &list)
                        .await
                        .unwrap_err()
                        .status,
                    404
                );
                assert_eq!(
                    routines
                        .dispatch_routines_pg(&context(viewer), "listForMentions", &mentions)
                        .await
                        .unwrap(),
                    json!([])
                );
            }
        }
        let current_status = || {
            sqlx::query_scalar::<_, String>("SELECT status FROM runs WHERE id = $1")
                .bind(run_id)
                .fetch_one(&f.pool)
        };
        assert_eq!(current_status().await.unwrap(), "queued");
        routines
            .dispatch_routines_pg(&context(&f.alice), "stopRun", &stop)
            .await
            .unwrap();
        assert_eq!(current_status().await.unwrap(), "cancelled");

        let create = |bot_id: &str| {
            json!({
                "botId": bot_id, "name": "Morning", "prompt": "Synthetic routine",
                "crons": ["0 9 * * *"], "timezone": "UTC", "active": false,
            })
        };
        for viewer in [&f.outsider, &f.former] {
            for bot_id in [&bot.id, "missing"] {
                let error = routines
                    .dispatch_routines_pg(&context(viewer), "create", &create(bot_id))
                    .await
                    .unwrap_err();
                assert_eq!(error.status, 404);
            }
        }
        let other = routines
            .dispatch_routines_pg(&context(&f.bob), "create", &create(&bot.id))
            .await
            .unwrap();
        let assigned: Option<String> =
            sqlx::query_scalar(r#"SELECT "memberUserId" FROM routines WHERE id = $1"#)
                .bind(other["id"].as_str().unwrap())
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(assigned.as_deref(), Some(f.bob.user_id.as_str()));
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&bot.id)
            .execute(&f.pool)
            .await
            .unwrap();
        for bot_id in [&bot.id, "missing"] {
            let error = routines
                .dispatch_routines_pg(&context(&f.alice), "create", &create(bot_id))
                .await
                .unwrap_err();
            assert_eq!(error.status, 404);
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_artifact_targets_match_the_current_chat() {
    with_fixture(async |f| {
        use crate::{artifact_storage::LocalArtifactStorage, artifacts_pg::PgArtifactsStore};
        let root = std::env::temp_dir().join(unique_id("conversation_artifacts"));
        std::fs::create_dir(&root).unwrap();
        let result = AssertUnwindSafe(async {
            let artifacts = PgArtifactsStore::with_storage_and_keyring(
                f.pool.clone(),
                LocalArtifactStorage::new(root.clone()),
                None,
            );
            let shared = f.bot("shared").await;
            let private = f.bot("private").await;
            let bob = f.store.get_bot(&f.bob, &private.id).await.unwrap();
            let create = |bot: &str, thread: &str| {
                json!({
                    "botId": bot, "expectedThreadId": thread, "name": "sample.png",
                    "mimeType": "image/png", "clientNonce": "upload",
                    "contentBase64": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aPw0AAAAASUVORK5CYII=" ,
                })
            };
            let owned = artifacts
                .dispatch_as(
                    &context(&f.alice),
                    "artifacts",
                    "create",
                    &create(&private.id, &private.thread_id),
                )
                .await
                .unwrap();
            for thread in [&private.thread_id, "missing"] {
                let error = artifacts
                    .dispatch_as(
                        &context(&f.bob),
                        "artifacts",
                        "create",
                        &create(&private.id, thread),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(error.status, 409);
            }
            let view = json!({"botId": private.id, "artifactId": owned["id"]});
            artifacts
                .dispatch_as(&context(&f.alice), "artifacts", "get", &view)
                .await
                .unwrap();
            assert_eq!(
                artifacts
                    .dispatch_as(&context(&f.bob), "artifacts", "get", &view)
                    .await
                    .unwrap_err()
                    .status,
                404
            );

            let bob_file = artifacts
                .dispatch_as(
                    &context(&f.bob),
                    "artifacts",
                    "create",
                    &create(&private.id, &bob.thread_id),
                )
                .await
                .unwrap();
            let listed = artifacts
                .dispatch_as(
                    &context(&f.bob),
                    "artifacts",
                    "list",
                    &json!({"botId": private.id}),
                )
                .await
                .unwrap();
            assert_eq!(listed.as_array().unwrap().len(), 1);
            assert_eq!(listed[0]["id"], bob_file["id"]);
            let listed = artifacts
                .dispatch_as(
                    &context(&f.alice),
                    "artifacts",
                    "listSpace",
                    &json!({"botId": private.id}),
                )
                .await
                .unwrap();
            assert_eq!(listed["items"][0]["id"], owned["id"]);

            let family_request = |procedure: &str, id: &Value| match procedure {
                "listVersions" => json!({"familyId": id}),
                _ => json!({"artifactId": id}),
            };
            for procedure in ["getById", "listVersions", "remove"] {
                for viewer in [&f.bob, &f.outsider, &f.former] {
                    let known = artifacts
                        .dispatch_as(
                            &context(viewer),
                            "artifacts",
                            procedure,
                            &family_request(procedure, &owned["id"]),
                        )
                        .await
                        .unwrap_err();
                    let unknown = artifacts
                        .dispatch_as(
                            &context(viewer),
                            "artifacts",
                            procedure,
                            &family_request(procedure, &json!("missing")),
                        )
                        .await
                        .unwrap_err();
                    assert_eq!(
                        (known.status, known.message),
                        (unknown.status, unknown.message)
                    );
                }
                artifacts
                    .dispatch_as(
                        &context(&f.alice),
                        "artifacts",
                        procedure,
                        &family_request(procedure, &owned["id"]),
                    )
                    .await
                    .unwrap();
            }
            let own_markup = json!({
                "botId": private.id, "expectedThreadId": bob.thread_id, "artifactId": bob_file["id"],
                "marks": [{"kind":"pin", "at":[0.5, 0.5]}], "clientNonce":"private-markup",
            });
            artifacts
                .dispatch_as(&context(&f.bob), "artifacts", "markUp", &own_markup)
                .await
                .unwrap();

            let common = artifacts
                .dispatch_as(
                    &context(&f.former),
                    "artifacts",
                    "create",
                    &create(&shared.id, &shared.thread_id),
                )
                .await
                .unwrap_err();
            assert_eq!(common.status, 404);
            let upload = |thread: &str| {
                let mut upload = create(&shared.id, thread);
                upload["clientNonce"] = json!("common-upload");
                upload
            };
            let common = artifacts
                .dispatch_as(
                    &context(&f.alice),
                    "artifacts",
                    "create",
                    &upload(&shared.thread_id),
                )
                .await
                .unwrap();
            let markup = |thread: &str| {
                json!({
                    "botId": shared.id, "expectedThreadId": thread, "artifactId": common["id"],
                    "marks": [{"kind":"pin", "at":[0.5, 0.5]}], "clientNonce":"markup",
                })
            };
            artifacts
                .dispatch_as(
                    &context(&f.bob),
                    "artifacts",
                    "markUp",
                    &markup(&shared.thread_id),
                )
                .await
                .unwrap();
            for thread in [&private.thread_id, "missing"] {
                let error = artifacts
                    .dispatch_as(&context(&f.bob), "artifacts", "markUp", &markup(thread))
                    .await
                    .unwrap_err();
                assert_eq!(error.status, 409);
            }
            for viewer in [&f.outsider, &f.former] {
                for bot_id in [&private.id, "missing"] {
                    let target = json!({"botId": bot_id});
                    for procedure in ["list", "listSpace"] {
                        let error = artifacts
                            .dispatch_as(&context(viewer), "artifacts", procedure, &target)
                            .await
                            .unwrap_err();
                        assert_eq!(error.status, 404);
                    }
                }
            }
        })
        .catch_unwind()
        .await;
        std::fs::remove_dir_all(&root)
            .expect("clean up the test's uniquely created artifact directory");
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_groups_keep_their_shared_audience() {
    with_fixture(async |f| {
        let private = f.bot("private").await;
        let shared = f.bot("shared").await;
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
        for bot in [&private, &shared] {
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
        f.store
            .send_message_detailed(
                &f.alice,
                &input(json!({"groupId": group_id, "text": "groupfixture"})),
            )
            .await
            .unwrap();
        let page = input(json!({"groupId": group_id}));
        assert_eq!(
            f.store
                .thread_messages(&f.bob, &page)
                .await
                .unwrap()
                .messages
                .len(),
            1
        );
        assert_eq!(
            f.store
                .search_thread_messages(&f.bob, "groupfixture")
                .await
                .unwrap()[0]
                .group_id
                .as_deref(),
            Some(group_id.as_str())
        );
        assert!(f.direct(&f.bob, &thread_id).await.is_some());
        missing(f.store.thread_messages(&f.former, &page).await);

        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(shared.id)
            .execute(&f.pool)
            .await
            .unwrap();
        missing(f.store.thread_messages(&f.bob, &page).await);
        assert!(f.direct(&f.bob, &thread_id).await.is_none());
        assert!(
            f.store
                .search_thread_messages(&f.bob, "groupfixture")
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}
