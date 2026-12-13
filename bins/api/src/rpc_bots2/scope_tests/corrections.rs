use super::*;

const SINGLE_IMPORT_DIGEST: &str =
    "220edf5f278cfaaede46e200c8bda30cb48ac13174439fe7cad2096391f1a677";
const BATCH_IMPORT_DIGEST: &str =
    "26e48bfce65530e20a9b9e42924e1f6c721e75d5961885378a085abbf462e0b0";

fn import_request(import_key: &str) -> Value {
    json!({
        "importKey": import_key,
        "files": [{"path": "brief.md", "content": "# Brief\nFixture text"}],
        "name": "  Imported  ",
        "description": " ",
        "selection": {"instructions": ["brief.md"], "memory": [], "skills": []},
    })
}

#[tokio::test]
async fn memory_imports_replay_typescript_digests() {
    let caller = actor("importer", "import-space");
    let store = Arc::new(InMemoryStore::new());
    let app = router(store.clone());
    for (key, digest, in_batch) in [
        ("single-import", SINGLE_IMPORT_DIGEST, false),
        ("batch-import", BATCH_IMPORT_DIGEST, true),
    ] {
        let original = store
            .import_bot(
                &caller,
                Some(key),
                digest,
                &CreateBotInput {
                    name: "Existing import".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let request = import_request(key);
        if in_batch {
            let rows = call(
                app.clone(),
                &caller,
                "importMany",
                json!({
                    "agents": [{"importKey": key, "files": request["files"], "workspaceFiles": []}],
                }),
                StatusCode::OK,
            )
            .await;
            assert_eq!(rows[0]["bot"]["id"], original.id);
        } else {
            let bot = call(
                app.clone(),
                &caller,
                "importCreate",
                request.clone(),
                StatusCode::OK,
            )
            .await;
            assert_eq!(bot["id"], original.id);
            let mut changed = request;
            changed["color"] = json!("#123456");
            let refusal = call(
                app.clone(),
                &caller,
                "importCreate",
                changed,
                StatusCode::CONFLICT,
            )
            .await;
            assert_eq!(refusal["data"]["reason"], "import_reused");
        }
    }
}

#[tokio::test]
async fn memory_imports_replay_old_digests_and_store_only_sha256_for_new_requests() {
    let caller = actor("importer", "import-space");
    let store = Arc::new(InMemoryStore::new());
    let app = router(store.clone());
    let key = "old-import";
    let legacy = "38de1f871d7ccd00";
    let existing = store
        .import_bot(
            &caller,
            Some(key),
            legacy,
            &CreateBotInput {
                name: "Legacy bot".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let replay = call(
        app.clone(),
        &caller,
        "importCreate",
        import_request(key),
        StatusCode::OK,
    )
    .await;
    assert_eq!(replay["id"], existing.id);

    let new_key = "new-import";
    let created = call(
        app,
        &caller,
        "importCreate",
        import_request(new_key),
        StatusCode::OK,
    )
    .await;
    let (digest, bot_id) = store.import_record(&caller, new_key).unwrap();
    assert_eq!(digest, SINGLE_IMPORT_DIGEST);
    assert_eq!(created["id"], bot_id);
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_replays_typescript_and_legacy_digest_rows() {
    fixture(async |f| {
        let original = f.bot(&f.creator, "Previously imported", "private").await;
        for (key, digest) in [
            ("single-import", SINGLE_IMPORT_DIGEST),
            ("batch-import", BATCH_IMPORT_DIGEST),
            ("legacy-import", "38de1f871d7ccd00"),
        ] {
            sqlx::query(r#"INSERT INTO agent_imports
                (id, "spaceId", "userId", "botId", source, created, "importKey", "requestDigest")
                VALUES ($1, $2, $3, $4, 'import', '{}'::jsonb, $1, $5)"#)
                .bind(key).bind(f.creator.space_id.as_str()).bind(f.creator.user_id.as_str())
                .bind(&original.id).bind(digest).execute(&f.pool).await.unwrap();
        }

        let imported = f.rpc(&f.creator, "importCreate", import_request(" single-import "), StatusCode::OK).await;
        assert_eq!(imported["id"], original.id);
        let batch = f.rpc(&f.creator, "importMany", json!({
            "agents": [{"importKey":"batch-import", "files":import_request("batch-import")["files"]}],
        }), StatusCode::OK).await;
        assert_eq!(batch[0]["bot"]["id"], original.id);
        let imported = f.rpc(&f.creator, "importCreate", import_request("legacy-import"), StatusCode::OK).await;
        assert_eq!(imported["id"], original.id);

        let mut mismatched = import_request("single-import");
        mismatched["includeSecrets"] = json!(true);
        let refusal = f.rpc(&f.creator, "importCreate", mismatched, StatusCode::CONFLICT).await;
        assert_eq!(refusal["data"]["reason"], "import_reused");
    }).await;
}

fn duplicate_source_input() -> CreateBotInput {
    serde_json::from_value(json!({
        "name": "Fixture source",
        "description": "Fixture description",
        "instructions": "Fixture instructions",
        "notifyOnFinish": false,
        "dailyCheckIns": false,
        "fleetManagement": false,
        "color": "#A97EFE",
        "computerMode": "dedicated",
        "conversationMode": "private",
    }))
    .unwrap()
}

fn set_duplicate_source_fields(bot_id: &str) -> UpdateBotInput {
    serde_json::from_value(json!({
        "botId": bot_id,
        "avatarSet": "rakazo",
        "modelProvider": "openai",
        "modelId": "model-fixture",
        "modelCredentialId": "credential-fixture",
        "thinkingLevel": "high",
        "disabledBuiltinTools": ["read_file"],
        "replyMode": "messages",
    }))
    .unwrap()
}

fn assert_duplicate_fields(source: &Bot, duplicate: &Bot, caller: &Actor) {
    assert_ne!(duplicate.id, source.id);
    assert_ne!(duplicate.thread_id, source.thread_id);
    assert_eq!(duplicate.owner_id.as_deref(), Some(caller.user_id.as_str()));
    assert_eq!(duplicate.space_id, source.space_id);
    assert_eq!(duplicate.name, "Fixture source copy");
    assert_eq!(duplicate.description, source.description);
    assert_eq!(duplicate.instructions, source.instructions);
    assert_eq!(duplicate.notify_on_finish, source.notify_on_finish);
    assert_eq!(duplicate.daily_check_ins, source.daily_check_ins);
    assert_eq!(duplicate.color, source.color);
    assert_eq!(duplicate.avatar_set, source.avatar_set);
    assert_eq!(
        duplicate.avatar_set_pinned,
        Some(source.avatar_set_pinned.unwrap_or(false))
    );
    assert_eq!(duplicate.computer_mode, ComputerMode::Dedicated);
    assert_eq!(duplicate.model_provider, source.model_provider);
    assert_eq!(duplicate.model_id, source.model_id);
    assert_eq!(duplicate.model_credential_id, source.model_credential_id);
    assert_eq!(duplicate.thinking_level, source.thinking_level);
    assert_eq!(
        duplicate.disabled_builtin_tools,
        source.disabled_builtin_tools
    );
    assert_eq!(duplicate.reply_mode, source.reply_mode);
    assert_eq!(duplicate.conversation_mode, source.conversation_mode);
    assert!(duplicate.fleet_management);
}

#[tokio::test]
async fn memory_duplicate_carries_typescript_fields_for_another_member() {
    let store = Arc::new(InMemoryStore::new());
    let creator = actor("copy-creator", "copy-space");
    let member = actor("copy-member", "copy-space");
    store.seed_space("copy-space", "Copy", &["copy-creator", "copy-member"], true);
    let source = store
        .create_bot(&creator, &duplicate_source_input())
        .unwrap();
    let source = store
        .update_bot(&creator, &set_duplicate_source_fields(&source.id))
        .unwrap();
    assert_eq!(
        source.model_credential_id,
        Some(Some("credential-fixture".into()))
    );
    let json = call(
        router(store.clone()),
        &member,
        "duplicate",
        json!({"botId":source.id}),
        StatusCode::OK,
    )
    .await;
    let id = json["id"].as_str().unwrap();
    assert_duplicate_fields(&source, &store.get_bot(&member, id).unwrap(), &member);
    let mut policy = rakazo_contracts::spaces::SpacePolicy::no_policy();
    policy.model = Some(rakazo_contracts::spaces::SpacePolicyModel {
        provider: "openai".into(),
        model_id: "locked-model".into(),
    });
    store.set_space_policy(member.space_id.as_str(), policy);
    let locked = store.duplicate_bot(&member, &source.id).unwrap();
    assert!(locked.model_provider.is_none());
    assert!(locked.model_id.is_none());
    assert!(locked.model_credential_id.is_none());
    assert!(locked.thinking_level.is_none());

    let opaque = store
        .create_bot(
            &creator,
            &CreateBotInput {
                name: "a18ab922-fdcb-4067-813c-8eba1482201f".into(),
                ..duplicate_source_input()
            },
        )
        .unwrap();
    assert!(
        store
            .duplicate_bot(&member, &opaque.id)
            .unwrap()
            .name
            .is_empty()
    );
}

#[tokio::test]
async fn memory_duplicate_copies_only_assignments_saved_by_the_caller() {
    let store = Arc::new(InMemoryStore::new());
    let creator = actor("copy-creator", "copy-space");
    let member = actor("copy-member", "copy-space");
    store.seed_space("copy-space", "Copy", &["copy-creator", "copy-member"], true);
    let source = store
        .create_bot(&creator, &duplicate_source_input())
        .unwrap();
    let fill = Arc::new(crate::rpc_registry_fill::FillStore::new());
    let mcp = crate::rpc_mcp2::McpStore::new_seeded().with_memory_assignments(store.clone());
    let app = router(store.clone())
        .merge(crate::rpc_registry_fill::router_with_store(
            store,
            fill.clone(),
        ))
        .merge(crate::rpc_mcp2::router_with_store(Arc::new(mcp)));

    fill.seed_mcp_server(
        creator.space_id.as_str(),
        creator.user_id.as_str(),
        "creator-server",
    );
    call_mcp(app.clone(), &creator, "replace", json!({
        "botId": source.id, "assignments": [{"serverId": "creator-server", "allowedTools": ["write"]}],
    })).await;
    fill.seed_mcp_server(
        member.space_id.as_str(),
        member.user_id.as_str(),
        "member-server",
    );
    let rows = call_mcp(app.clone(), &member, "replace", json!({
        "botId": source.id,
        "assignments": [{"serverId": "member-server", "allowAllTools": false, "allowedTools": ["read", "search"]}],
    })).await;
    let duplicate = call(
        app.clone(),
        &member,
        "duplicate",
        json!({"botId": source.id}),
        StatusCode::OK,
    )
    .await;
    let owned = call_mcp(
        app.clone(),
        &member,
        "list",
        json!({"botId": duplicate["id"]}),
    )
    .await;
    assert_eq!(owned.as_array().unwrap().len(), 1);
    assert_ne!(owned[0]["id"], rows[0]["id"]);
    assert_eq!(owned[0]["botId"], duplicate["id"]);
    for field in ["serverId", "allowAllTools", "allowedTools"] {
        assert_eq!(owned[0][field], rows[0][field]);
    }
    let others = call_mcp(app, &creator, "list", json!({"botId": duplicate["id"]})).await;
    assert_eq!(others, json!([]));
}

async fn call_mcp(app: axum::Router, actor: &Actor, procedure: &str, input: Value) -> Value {
    use axum::{Extension, body::Body, http::Request};
    use tower::ServiceExt;

    let response = app
        .layer(Extension(ActorContext {
            actor: actor.clone(),
            session_id: None,
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        }))
        .oneshot(
            Request::post(format!("/rpc/mcp/assignments/{procedure}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"json":input}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice::<Value>(&bytes).unwrap()["json"].clone()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_duplicate_carries_fields_and_only_the_callers_assignments() {
    fixture(async |f| {
        let source = f.store.inner.create_bot(&f.creator, &duplicate_source_input()).await.unwrap();
        sqlx::query(r#"INSERT INTO user_model_credentials
            (id, "userId", provider, label, "secretId", "updatedAt")
            VALUES ('credential-fixture', $1, 'openai', 'Model fixture', 'secret-fixture', now())"#)
            .bind(f.creator.user_id.as_str()).execute(&f.pool).await.unwrap();
        f.store.inner.update_bot(&f.creator, &set_duplicate_source_fields(&source.id)).await.unwrap();
        f.store.inner.set_bot_computer(&f.creator, &source.id, ComputerMode::Dedicated)
            .await.unwrap();
        sqlx::query(r#"UPDATE bots SET "avatarSetPinned" = true WHERE id = $1"#)
            .bind(&source.id).execute(&f.pool).await.unwrap();
        let source = f.view(&f.creator, &source.id).await;
        for (id, member, allow_all, tools) in [
            ("caller-one", &f.member, false, json!(["read", "search"])),
            ("caller-two", &f.member, true, json!([])),
            ("creator-one", &f.creator, true, json!(["write"])),
        ] {
            sqlx::query(r#"INSERT INTO mcp_servers
                (id, "spaceId", "userId", slug, name, transport, "updatedAt")
                VALUES ($1, $2, $3, $1, $1, 'remote', now())"#)
                .bind(id).bind(member.space_id.as_str()).bind(member.user_id.as_str())
                .execute(&f.pool).await.unwrap();
            sqlx::query(r#"INSERT INTO bot_mcp_servers
                (id, "spaceId", "botId", "userId", "serverId", "allowAllTools", "allowedTools", "updatedAt")
                VALUES ($1, $2, $3, $4, $1, $5, $6, now())"#)
                .bind(id).bind(member.space_id.as_str()).bind(&source.id)
                .bind(member.user_id.as_str()).bind(allow_all).bind(tools)
                .execute(&f.pool).await.unwrap();
        }

        let output = f.rpc(&f.member, "duplicate", json!({"botId": source.id}), StatusCode::OK).await;
        let duplicate = f.view(&f.member, output["id"].as_str().unwrap()).await;
        assert_duplicate_fields(&source, &duplicate, &f.member);
        let assignments: Vec<(String, String, bool, Value)> = sqlx::query_as(
            r#"SELECT "userId", "serverId", "allowAllTools", "allowedTools" FROM bot_mcp_servers
               WHERE "botId" = $1 AND "spaceId" = $2 ORDER BY "serverId""#,
        )
        .bind(&duplicate.id).bind(f.member.space_id.as_str()).fetch_all(&f.pool).await.unwrap();
        assert_eq!(assignments, vec![
            (f.member.user_id.to_string(), "caller-one".into(), false, json!(["read", "search"])),
            (f.member.user_id.to_string(), "caller-two".into(), true, json!([])),
        ]);

        sqlx::query(r#"INSERT INTO space_policies ("spaceId","modelProvider","modelId","updatedAt")
                       VALUES ($1,'anthropic','locked-model',now())"#)
            .bind(f.member.space_id.as_str()).execute(&f.pool).await.unwrap();
        let locked = f.store.duplicate_bot_pg(&f.member, &source.id).await.unwrap();
        assert!(locked.model_provider.is_none());
        assert!(locked.model_id.is_none());
        assert!(locked.model_credential_id.is_none());
        assert!(locked.thinking_level.is_none());
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_damaged_bot_history_and_missing_chat_do_not_break_either_list() {
    fixture(async |f| {
        let malformed = f.bot(&f.creator, "Malformed history", "shared").await;
        let threadless = f.bot(&f.creator, "Missing chat", "shared").await;
        let healthy = f.bot(&f.creator, "Healthy", "shared").await;
        sqlx::query(r#"UPDATE bots SET "instructionHistory" = '{"invalid":true}' WHERE id = $1"#)
            .bind(&malformed.id)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM threads WHERE id = $1")
            .bind(&threadless.thread_id)
            .execute(&f.pool)
            .await
            .unwrap();

        assert!(
            f.store
                .inner
                .get_bot(&f.creator, &malformed.id)
                .await
                .is_err()
        );
        let active = f.store.inner.list_bots(&f.member).await.unwrap();
        assert_eq!(
            active.iter().map(|bot| &bot.id).collect::<Vec<_>>(),
            [&malformed.id, &healthy.id]
        );
        assert!(active.iter().all(|bot| bot.instruction_history.is_none()));
        for bot in [&malformed, &threadless, &healthy] {
            f.store.archive_bot_pg(&f.creator, &bot.id).await.unwrap();
        }
        let archived = f.store.list_archived_bots_pg(&f.member).await.unwrap();
        assert_eq!(
            archived.iter().map(|bot| &bot.id).collect::<Vec<_>>(),
            [&malformed.id, &healthy.id]
        );
        assert!(archived.iter().all(|bot| bot.instruction_history.is_none()));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_preview_damage_and_unavailable_key_are_per_message() {
    use rakazo_auth::{
        content_crypto::ContentLocation,
        content_rows::{ContentKeyRing, seal_message_blocks},
    };

    fixture(async |f| {
        let damaged_bot = f.bot(&f.creator, "Damaged", "shared").await;
        let healthy_bot = f.bot(&f.creator, "Healthy", "shared").await;
        let locked_bot = f.bot(&f.creator, "Locked", "shared").await;
        let make_group = |name| {
            let store = &f.store;
            let caller = &f.creator;
            let ids = [damaged_bot.id.clone(), healthy_bot.id.clone()];
            async move {
                store
                    .create_group_validated_pg(caller, name, &ids)
                    .await
                    .unwrap()
            }
        };
        let damaged_group = make_group("Damaged group").await;
        let locked_group = make_group("Locked group").await;
        let healthy_group = make_group("Healthy group").await;
        for thread in [&healthy_bot.thread_id, healthy_group.thread_id.as_str()] {
            f.message(thread, "Healthy preview").await;
        }
        let ring = || {
            Arc::new(
                ContentKeyRing::from_env(&|name| {
                    (name == "ENCRYPTION_KEY").then(|| "55".repeat(32))
                })
                .unwrap(),
            )
        };
        let writer = PgStore::new(f.pool.clone()).with_content_ring(Some(ring()));
        let key = writer
            .ensure_current_key(f.creator.space_id.as_str())
            .await
            .unwrap()
            .unwrap();
        for (thread, kind) in [
            (damaged_bot.thread_id.as_str(), "block"),
            (damaged_group.thread_id.as_str(), "envelope"),
            (locked_bot.thread_id.as_str(), "sealed"),
            (locked_group.thread_id.as_str(), "sealed"),
        ] {
            f.message(thread, "Original preview").await;
            let location = ContentLocation {
                table: "messages".into(),
                column: "blocks".into(),
                row_id: thread.into(),
                owner: thread.into(),
            };
            let blocks = match kind {
                "block" => json!([{"kind":"future_block"}]),
                "envelope" => {
                    let field = rakazo_auth::content_crypto::SEALED_FIELD;
                    json!([{(field): "damaged envelope"}])
                }
                _ => seal_message_blocks(
                    &key,
                    &location,
                    &json!([{"kind":"text","text":"Sealed preview"}]),
                ),
            };
            sqlx::query("UPDATE messages SET blocks = $2 WHERE id = $1")
                .bind(thread)
                .bind(blocks)
                .execute(&f.pool)
                .await
                .unwrap();
        }

        let listed = f.store.inner.list_bots(&f.member).await.unwrap();
        for (id, preview) in [
            (&damaged_bot.id, ""),
            (&locked_bot.id, ""),
            (&healthy_bot.id, "Healthy preview"),
        ] {
            assert_eq!(
                listed.iter().find(|bot| &bot.id == id).unwrap().preview,
                preview
            );
        }
        let listed = f.store.list_groups_active_pg(&f.member).await.unwrap();
        for (id, preview) in [
            (&damaged_group.id, ""),
            (&locked_group.id, ""),
            (&healthy_group.id, "Healthy preview"),
        ] {
            assert_eq!(
                listed.iter().find(|group| &group.id == id).unwrap().preview,
                preview
            );
        }

        let reader = Arc::new(PgStore::new(f.pool.clone()).with_content_ring(Some(ring())));
        sqlx::query("ALTER TABLE space_keys RENAME TO unavailable_space_keys")
            .execute(&f.pool)
            .await
            .unwrap();
        assert!(reader.list_bots(&f.member).await.is_err());
        let reader = PgBots2Store::new(reader);
        assert!(reader.list_groups_active_pg(&f.member).await.is_err());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_template_reads_skip_only_damaged_templates() {
    fixture(async |f| {
        let mut ids = Vec::new();
        for name in ["Damaged", "Healthy"] {
            let bot = f.bot(&f.creator, name, "shared").await;
            let draft = f
                .store
                .template_draft_pg(&f.creator, &bot.id, false)
                .await
                .unwrap();
            let share = f
                .store
                .share_template_pg(
                    &f.creator,
                    &ShareBotTemplateInput {
                        bot_id: bot.id,
                        fingerprint: template_fingerprint(&draft),
                        summary: "Fixture template".into(),
                    },
                )
                .await
                .unwrap();
            ids.push(share.id);
        }
        sqlx::query(
            r#"UPDATE bot_template_shares SET template = '{"invalid":true}' WHERE id = $1"#,
        )
        .bind(&ids[0])
        .execute(&f.pool)
        .await
        .unwrap();
        let pending = f
            .store
            .list_template_shares_pg(&f.outsider, BotTemplateShareStatus::Pending)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, ids[1]);
        // A fixture view enforces the context even when TEST_DATABASE_URL uses a superuser.
        sqlx::raw_sql(
            r#"
            ALTER TABLE bots RENAME TO fixture_bots;
            CREATE VIEW bots AS SELECT * FROM fixture_bots
            WHERE "spaceId" = current_setting('app.space_id', true)
               OR current_setting('app.rls_bypass', true) = 'on';
        "#,
        )
        .execute(&f.pool)
        .await
        .unwrap();
        assert!(
            f.store
                .review_template_share_pg(
                    &f.outsider,
                    &ReviewBotTemplateShareInput::Approve { id: ids[0].clone() }
                )
                .await
                .is_err()
        );
        f.store
            .review_template_share_pg(
                &f.outsider,
                &ReviewBotTemplateShareInput::Approve { id: ids[1].clone() },
            )
            .await
            .unwrap();
        sqlx::query(
            r#"UPDATE bot_template_shares SET status = 'approved', version = 1 WHERE id = $1"#,
        )
        .bind(&ids[0])
        .execute(&f.pool)
        .await
        .unwrap();
        for (id, readable) in [(&ids[0], false), (&ids[1], true)] {
            let template_id: String =
                sqlx::query_scalar(r#"SELECT "templateId" FROM bot_template_shares WHERE id = $1"#)
                    .bind(id)
                    .fetch_one(&f.pool)
                    .await
                    .unwrap();
            assert_eq!(
                f.store
                    .find_approved_template_pg(&f.outsider, &template_id)
                    .await
                    .unwrap()
                    .is_some(),
                readable
            );
        }
    })
    .await;
}

async fn webhook_events(pool: &PgPool) -> Vec<(String, Value)> {
    let security: Vec<(String, Value)> =
        sqlx::query_as("SELECT type, metadata FROM security_events ORDER BY type, metadata")
            .fetch_all(pool)
            .await
            .unwrap();
    let audit: Vec<(String, Value)> = sqlx::query_as(
        r#"SELECT action, metadata FROM audit_events WHERE "targetType" = 'webhook'
           AND outcome = 'success' ORDER BY action, metadata"#,
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(audit, security);
    security
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_webhook_events_commit_with_the_key_and_noop_records_nothing() {
    fixture(async |f| {
        let bot = f.bot(&f.creator, "Webhook", "shared").await;
        assert!(f.store.ensure_webhook_secret_pg(&f.member, &bot.id).await.is_err());
        assert!(webhook_events(&f.pool).await.is_empty());
        let original = f.store.ensure_webhook_secret_pg(&f.creator, &bot.id).await.unwrap().unwrap();
        for actor in [&f.creator, &f.member] {
            assert!(f.store.ensure_webhook_secret_pg(actor, &bot.id).await.unwrap().is_none());
        }
        assert_eq!(webhook_events(&f.pool).await, vec![
            ("credential.created".into(), json!({
                "procedure":"bots.ensureWebhookSecret", "kind":"webhook", "botId":bot.id,
            })),
        ]);

        sqlx::query(
            "ALTER TABLE audit_events ADD CONSTRAINT refuse_rotation CHECK (action <> 'credential.changed')",
        ).execute(&f.pool).await.unwrap();
        assert!(f.store.rotate_webhook_secret_pg(&f.creator, &bot.id).await.is_err());
        assert_eq!(webhook_events(&f.pool).await.len(), 1);
        let still_current: String = sqlx::query_scalar(
            r#"SELECT s.ciphertext FROM bots b JOIN secrets s ON s.id = b."webhookSecretId" WHERE b.id = $1"#,
        ).bind(&bot.id).fetch_one(&f.pool).await.unwrap();
        assert!(still_current == original, "failed rotation changed the original key");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM secrets")
            .fetch_one(&f.pool).await.unwrap();
        assert_eq!(count, 1);

        sqlx::query("ALTER TABLE audit_events DROP CONSTRAINT refuse_rotation")
            .execute(&f.pool).await.unwrap();
        f.store.rotate_webhook_secret_pg(&f.creator, &bot.id).await.unwrap();
        assert_eq!(webhook_events(&f.pool).await, vec![
            ("credential.changed".into(), json!({
                "procedure":"bots.rotateWebhookSecret", "kind":"webhook", "botId":bot.id,
            })),
            ("credential.created".into(), json!({
                "procedure":"bots.ensureWebhookSecret", "kind":"webhook", "botId":bot.id,
            })),
        ]);
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_webhook_reveal_and_rotation_serialize_and_leave_both_events() {
    fixture(async |f| {
        let bot = f.bot(&f.creator, "Webhook", "shared").await;
        f.store
            .ensure_webhook_secret_pg(&f.creator, &bot.id)
            .await
            .unwrap()
            .unwrap();
        for reveal_first in [true, false] {
            let old = f
                .store
                .reveal_webhook_secret(&f.creator, &bot.id)
                .await
                .unwrap();
            let mut lock = f.pool.begin().await.unwrap();
            sqlx::query("SELECT id FROM bots WHERE id = $1 FOR UPDATE")
                .bind(&bot.id)
                .execute(&mut *lock)
                .await
                .unwrap();
            let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *lock)
                .await
                .unwrap();

            let start = |reveal| {
                let store = f.store.clone();
                let actor = f.creator.clone();
                let id = bot.id.clone();
                tokio::spawn(async move {
                    if reveal {
                        store.reveal_webhook_secret(&actor, &id).await.unwrap()
                    } else {
                        store.rotate_webhook_secret_pg(&actor, &id).await.unwrap()
                    }
                })
            };
            let first = start(reveal_first);
            let first_waiter = super::blocked_by(&f.pool, blocker).await;
            let second = start(!reveal_first);
            tokio::time::timeout(std::time::Duration::from_secs(15), async {
                loop {
                    let both_waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE pid <> $2 AND pg_blocking_pids(pid) && ARRAY[$1, $2])",
                    )
                    .bind(blocker)
                    .bind(first_waiter)
                    .fetch_one(&f.pool)
                    .await
                    .unwrap();
                    if both_waiting {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("reveal and rotation must both reach the bot lock");
            lock.commit().await.unwrap();
            let first = first.await.unwrap();
            let second = second.await.unwrap();
            let (revealed, rotated) = if reveal_first {
                (first, second)
            } else {
                (second, first)
            };
            let expected = if reveal_first { &old } else { &rotated };
            assert!(
                &revealed == expected,
                "reveal selected a key outside its lock order"
            );
            assert!(old != rotated, "rotation did not replace the key");
        }
        let events = webhook_events(&f.pool).await;
        for (kind, count) in [
            ("credential.created", 1),
            ("credential.changed", 2),
            ("credential.revealed", 4),
        ] {
            assert_eq!(
                events.iter().filter(|(event, _)| event == kind).count(),
                count
            );
        }
    })
    .await;
}
