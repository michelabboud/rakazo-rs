use std::sync::Arc;

use axum::http::StatusCode;
use rakazo_contracts::bots::UpdateBotInput;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::*;
use crate::store::BOT_SETTINGS_FORBIDDEN;

mod corrections;
mod fixture;
use fixture::{actor, call, fixture, unknown};

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_and_group_views_use_current_member_chats() {
    fixture(async |f| {
        let shared = f.bot(&f.creator, "Shared", "shared").await;
        let private = f.bot(&f.creator, "Private", "private").await;
        let archived = f.bot(&f.creator, "Archived", "private").await;
        let group = f
            .store
            .create_group_validated_pg(
                &f.member,
                "Team",
                &[archived.id.clone(), private.id.clone(), shared.id.clone()],
            )
            .await
            .unwrap();
        f.message(&shared.thread_id, "shared chat").await;
        f.message(&private.thread_id, "creator chat").await;
        f.message(&archived.thread_id, "archived creator chat")
            .await;
        f.message(group.thread_id.as_str(), "group chat").await;
        f.unread(&f.member, &shared.thread_id).await;
        f.unread(&f.creator, &private.thread_id).await;
        f.unread(&f.member, group.thread_id.as_str()).await;
        f.store
            .archive_bot_pg(&f.creator, &archived.id)
            .await
            .unwrap();
        f.remove_membership(&f.former).await;

        let common = f.view(&f.member, &shared.id).await;
        assert_eq!(common.thread_id, shared.thread_id);
        assert_eq!(common.preview, "shared chat");
        assert!(common.unread);
        assert!(common.snoozed_until.is_some());
        assert!(!f.view(&f.creator, &shared.id).await.unread);
        let own = f.view(&f.creator, &private.id).await;
        assert_eq!(own.thread_id, private.thread_id);
        assert_eq!(own.preview, "creator chat");
        assert!(own.unread);
        let peer = f.view(&f.member, &private.id).await;
        assert_ne!(peer.thread_id, private.thread_id);
        assert!(!peer.thread_id.is_empty());
        assert_eq!(peer.preview, "");
        assert!(!peer.unread);
        f.message(&peer.thread_id, "member chat").await;
        assert_eq!(f.view(&f.member, &private.id).await.preview, "member chat");
        assert_eq!(f.view(&f.owner, &private.id).await.preview, "");

        for viewer in [&f.former, &f.outsider] {
            unknown(f.store.get_bot2(viewer, &shared.id, false).await);
            unknown(f.store.get_bot2(viewer, &private.id, false).await);
            unknown(f.store.get_bot2(viewer, &archived.id, true).await);
            assert_eq!(
                f.rpc(viewer, "listArchived", Value::Null, StatusCode::OK)
                    .await,
                json!([])
            );
            assert!(
                f.store
                    .list_groups_active_pg(viewer)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        unknown(f.store.get_bot2(&f.creator, &archived.id, false).await);
        let rows = f
            .rpc(&f.member, "listArchived", Value::Null, StatusCode::OK)
            .await;
        assert_eq!(rows[0]["id"], archived.id);
        assert_eq!(rows[0]["preview"], "");
        assert_eq!(rows[0]["unread"], false);
        let archived_peer = f
            .store
            .get_bot2(&f.member, &archived.id, true)
            .await
            .unwrap();
        assert_eq!(rows[0]["threadId"], archived_peer.thread_id);
        assert!(!archived_peer.thread_id.is_empty());
        assert_ne!(archived_peer.thread_id, archived.thread_id);
        let rows = f
            .rpc(&f.creator, "listArchived", Value::Null, StatusCode::OK)
            .await;
        assert_eq!(rows[0]["preview"], "archived creator chat");

        let groups = f.store.list_groups_active_pg(&f.member).await.unwrap();
        assert_eq!(groups.len(), 1);
        let visible = &groups[0];
        assert_eq!(visible.id, group.id);
        assert_eq!(visible.thread_id, group.thread_id);
        assert_eq!(visible.preview, "group chat");
        assert!(visible.unread);
        assert!(visible.snoozed_until.is_some());
        assert_eq!(
            visible
                .members
                .iter()
                .map(|m| m.bot_id.as_str())
                .collect::<Vec<_>>(),
            vec![private.id.as_str(), shared.id.as_str()],
        );
        assert!(!f.store.list_groups_active_pg(&f.creator).await.unwrap()[0].unread);
        f.store.archive_bot_pg(&f.member, &shared.id).await.unwrap();
        assert!(
            f.store
                .list_groups_active_pg(&f.member)
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_settings_and_removal_preview_follow_roles() {
    fixture(async |f| {
        let shared = f.bot(&f.creator, "Shared", "shared").await;
        let private = f.bot(&f.creator, "Private", "private").await;
        let group = f
            .store
            .create_group_validated_pg(&f.member, "Duo", &[shared.id.clone(), private.id.clone()])
            .await
            .unwrap();
        let shared_input = json!({"botId": shared.id});
        let private_input = json!({"botId": private.id});
        f.remove_membership(&f.former).await;

        for procedure in ["archive", "restore"] {
            let denied = f
                .rpc(
                    &f.member,
                    procedure,
                    private_input.clone(),
                    StatusCode::FORBIDDEN,
                )
                .await;
            assert_eq!(denied["message"], BOT_SETTINGS_FORBIDDEN);
            f.rpc(&f.owner, procedure, private_input.clone(), StatusCode::OK)
                .await;
            f.rpc(&f.creator, procedure, private_input.clone(), StatusCode::OK)
                .await;
            f.rpc(&f.member, procedure, shared_input.clone(), StatusCode::OK)
                .await;
        }
        for viewer in [&f.creator, &f.owner] {
            let preview = f
                .rpc(
                    viewer,
                    "removePreview",
                    shared_input.clone(),
                    StatusCode::OK,
                )
                .await;
            assert_eq!(preview[0]["id"], group.id.as_str());
        }
        let denied = f
            .rpc(
                &f.member,
                "removePreview",
                shared_input.clone(),
                StatusCode::FORBIDDEN,
            )
            .await;
        assert_eq!(denied["message"], crate::store::SPACE_OWNER_REQUIRED);

        let duplicate = f
            .rpc(
                &f.member,
                "duplicate",
                private_input.clone(),
                StatusCode::OK,
            )
            .await;
        assert_ne!(duplicate["id"], private.id);
        let duplicate_id = duplicate["id"].as_str().unwrap();
        let duplicate = f.view(&f.member, duplicate_id).await;
        assert_eq!(
            duplicate.owner_id.as_deref(),
            Some(f.member.user_id.as_str())
        );
        assert_ne!(duplicate.thread_id, private.thread_id);

        for bot in [&shared, &private] {
            let update: UpdateBotInput = serde_json::from_value(json!({
                "botId": bot.id, "instructions": "Updated instructions",
            }))
            .unwrap();
            f.store.inner.update_bot(&f.creator, &update).await.unwrap();
        }
        let restore_input = |bot: &Bot| {
            json!({
                "botId": bot.id, "versionId": bot.instruction_history.as_ref().unwrap()[0].id,
                "expectedInstructions": "Updated instructions",
            })
        };
        let shared_restore = restore_input(&f.view(&f.creator, &shared.id).await);
        let private_restore = restore_input(&f.view(&f.creator, &private.id).await);
        let denied = f
            .rpc(
                &f.member,
                "restoreInstructions",
                private_restore.clone(),
                StatusCode::FORBIDDEN,
            )
            .await;
        assert_eq!(denied["message"], BOT_SETTINGS_FORBIDDEN);
        let restored = f
            .rpc(
                &f.owner,
                "restoreInstructions",
                private_restore.clone(),
                StatusCode::OK,
            )
            .await;
        assert_eq!(restored["instructions"], "Original instructions");
        assert_eq!(
            restored["threadId"],
            f.view(&f.owner, &private.id).await.thread_id
        );
        f.rpc(
            &f.member,
            "restoreInstructions",
            shared_restore,
            StatusCode::OK,
        )
        .await;

        let private_computer = json!({"botId": private.id, "mode": "dedicated"});
        let shared_computer = json!({"botId": shared.id, "mode": "dedicated"});
        let denied = f
            .rpc(
                &f.member,
                "setComputer",
                private_computer.clone(),
                StatusCode::FORBIDDEN,
            )
            .await;
        assert_eq!(denied["message"], BOT_SETTINGS_FORBIDDEN);
        let switched = f
            .rpc(
                &f.owner,
                "setComputer",
                private_computer.clone(),
                StatusCode::OK,
            )
            .await;
        assert_eq!(switched["computerMode"], "dedicated");
        f.rpc(&f.member, "setComputer", shared_computer, StatusCode::OK)
            .await;

        for (procedure, input) in [
            ("archive", private_input.clone()),
            ("restore", private_input.clone()),
            ("removePreview", private_input.clone()),
            ("duplicate", private_input.clone()),
            ("restoreInstructions", private_restore),
            ("setComputer", private_computer),
        ] {
            for viewer in [&f.former, &f.outsider] {
                f.rpc(viewer, procedure, input.clone(), StatusCode::NOT_FOUND)
                    .await;
            }
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_delivery_settings_and_webhook_keys_follow_roles() {
    fixture(async |f| {
        let bot = f.bot(&f.creator, "Delivery", "shared").await;
        let owned_by_former = f.bot(&f.former, "Former", "private").await;
        let bot_input = json!({"botId": bot.id});
        let claim = json!({"botId": bot.id, "name": "delivery-bot"});
        f.rpc(
            &f.former,
            "claimEmailAddress",
            json!({"botId": owned_by_former.id, "name": "other-bot"}),
            StatusCode::OK,
        )
        .await;
        f.rpc(
            &f.former,
            "ensureWebhookSecret",
            json!({"botId": owned_by_former.id}),
            StatusCode::OK,
        )
        .await;
        f.remove_membership(&f.former).await;
        sqlx::query(
            r#"INSERT INTO user_devices (id, "userId", name, platform, "tokenHash")
                       VALUES ('paired-device', $1, 'Paired device', 'linux', 'fixture')"#,
        )
        .bind(f.creator.user_id.as_str())
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(r#"UPDATE bots SET "browserEgress" = $1 WHERE id = $2"#)
            .bind(json!({"deviceId":"paired-device", "hosts":["example.test"]}))
            .bind(&bot.id)
            .execute(&f.pool)
            .await
            .unwrap();

        let egress = f
            .rpc(
                &f.creator,
                "browserEgress",
                bot_input.clone(),
                StatusCode::OK,
            )
            .await;
        assert_eq!(egress["available"], true);
        assert_eq!(egress["setting"]["deviceId"], "paired-device");
        for viewer in [&f.member, &f.owner] {
            let no_egress = f
                .rpc(viewer, "browserEgress", bot_input.clone(), StatusCode::OK)
                .await;
            assert_eq!(no_egress, json!({"available": false, "setting": null}));
            let denied = f
                .rpc(
                    viewer,
                    "clearBrowserEgress",
                    bot_input.clone(),
                    StatusCode::FORBIDDEN,
                )
                .await;
            assert_eq!(denied["message"], BROWSER_ROUTING_FORBIDDEN);
            assert!(
                f.rpc(viewer, "emailAddress", bot_input.clone(), StatusCode::OK)
                    .await
                    .is_null()
            );
            f.rpc(
                viewer,
                "claimEmailAddress",
                claim.clone(),
                StatusCode::FORBIDDEN,
            )
            .await;
            let denied = f
                .rpc(
                    viewer,
                    "ensureWebhookSecret",
                    bot_input.clone(),
                    StatusCode::FORBIDDEN,
                )
                .await;
            assert_eq!(denied["message"], WEBHOOK_CREATE_FORBIDDEN);
            f.rpc(
                viewer,
                "rotateWebhookSecret",
                bot_input.clone(),
                StatusCode::FORBIDDEN,
            )
            .await;
            let denied = f
                .rpc(
                    viewer,
                    "revealWebhookSecret",
                    bot_input.clone(),
                    StatusCode::FORBIDDEN,
                )
                .await;
            assert_eq!(denied["code"], "FORBIDDEN");
        }

        f.rpc(
            &f.creator,
            "clearBrowserEgress",
            bot_input.clone(),
            StatusCode::OK,
        )
        .await;
        let egress = f
            .rpc(
                &f.creator,
                "browserEgress",
                bot_input.clone(),
                StatusCode::OK,
            )
            .await;
        assert_eq!(egress["available"], false);
        let claimed = f
            .rpc(
                &f.creator,
                "claimEmailAddress",
                claim.clone(),
                StatusCode::OK,
            )
            .await;
        let address = f
            .rpc(
                &f.creator,
                "emailAddress",
                bot_input.clone(),
                StatusCode::OK,
            )
            .await;
        assert_eq!(address["address"], claimed["address"]);
        let addresses = f
            .rpc(&f.creator, "emailAddresses", Value::Null, StatusCode::OK)
            .await;
        assert_eq!(addresses["addresses"][0]["address"], claimed["address"]);
        let addresses = f
            .rpc(&f.member, "emailAddresses", Value::Null, StatusCode::OK)
            .await;
        assert_eq!(addresses["addresses"], json!([]));

        let (first, second) = tokio::join!(
            f.rpc(
                &f.creator,
                "ensureWebhookSecret",
                bot_input.clone(),
                StatusCode::OK
            ),
            f.rpc(
                &f.creator,
                "ensureWebhookSecret",
                bot_input.clone(),
                StatusCode::OK
            ),
        );
        assert_ne!(first["secret"].is_string(), second["secret"].is_string());
        for viewer in [&f.member, &f.owner] {
            let existing = f
                .rpc(
                    viewer,
                    "ensureWebhookSecret",
                    bot_input.clone(),
                    StatusCode::OK,
                )
                .await;
            assert!(existing["secret"].is_null());
            assert_eq!(existing["webhookConfigured"], true);
        }
        let rotated = f
            .rpc(
                &f.creator,
                "rotateWebhookSecret",
                bot_input.clone(),
                StatusCode::OK,
            )
            .await;
        assert!(rotated["secret"].is_string());
        assert!(rotated["secret"] != first["secret"] && rotated["secret"] != second["secret"]);
        let denied = f
            .rpc(
                &f.creator,
                "revealWebhookSecret",
                bot_input.clone(),
                StatusCode::FORBIDDEN,
            )
            .await;
        assert_eq!(denied["code"], IDENTITY_CONFIRMATION_REQUIRED);

        for (procedure, own_input, other_input) in [
            (
                "browserEgress",
                json!({"botId": owned_by_former.id}),
                bot_input.clone(),
            ),
            (
                "clearBrowserEgress",
                json!({"botId": owned_by_former.id}),
                bot_input.clone(),
            ),
            (
                "emailAddress",
                json!({"botId": owned_by_former.id}),
                bot_input.clone(),
            ),
            (
                "claimEmailAddress",
                json!({"botId": owned_by_former.id, "name":"other-bot"}),
                claim,
            ),
            (
                "ensureWebhookSecret",
                json!({"botId": owned_by_former.id}),
                bot_input.clone(),
            ),
            (
                "rotateWebhookSecret",
                json!({"botId": owned_by_former.id}),
                bot_input.clone(),
            ),
            (
                "revealWebhookSecret",
                json!({"botId": owned_by_former.id}),
                bot_input,
            ),
        ] {
            f.rpc(&f.former, procedure, own_input, StatusCode::NOT_FOUND)
                .await;
            f.rpc(&f.outsider, procedure, other_input, StatusCode::NOT_FOUND)
                .await;
        }
        f.rpc(
            &f.former,
            "emailAddresses",
            Value::Null,
            StatusCode::NOT_FOUND,
        )
        .await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_imports_and_template_creation_require_current_membership() {
    fixture(async |f| {
        let shared = f.bot(&f.creator, "Shared", "shared").await;
        let private = f.bot(&f.creator, "Private", "private").await;
        let foreign = f.bot(&f.outsider, "Other workspace", "shared").await;
        f.remove_membership(&f.former).await;
        let files =
            json!([{"path": "brief.md", "content": "# Fixture briefing\n\nPrepare a note."}]);
        let preview = json!({"files": files});
        let import = json!({
            "files": files, "name": "Imported", "description": "", "importKey": "fixture-import",
            "selection": {"instructions":["brief.md"], "memory":[], "skills":[]},
        });
        let bulk = json!({"agents": [{"files":files, "importKey":"fixture-bulk"}]});
        let groups =
            json!({"groups": [{"name":"Imported group", "botIds":[shared.id, private.id]}]});
        let template = json!({"templateId":"morning-briefing","version":1});
        for (procedure, input) in [
            ("importPreview", preview),
            ("importCreate", import.clone()),
            ("importMany", bulk.clone()),
            ("importGroups", groups.clone()),
            ("createFromTemplate", template.clone()),
        ] {
            f.rpc(&f.member, procedure, input.clone(), StatusCode::OK)
                .await;
            f.rpc(&f.former, procedure, input, StatusCode::NOT_FOUND)
                .await;
        }
        let replay = f
            .rpc(&f.member, "importCreate", import, StatusCode::OK)
            .await;
        assert_eq!(replay["name"], "Imported");
        let replay = f
            .rpc(
                &f.member,
                "createFromTemplate",
                template.clone(),
                StatusCode::OK,
            )
            .await;
        assert_eq!(replay["created"], false);
        let groups = f
            .rpc(&f.member, "importGroups", groups, StatusCode::OK)
            .await;
        assert_eq!(groups[0]["group"]["members"][0]["botId"], shared.id);
        assert_eq!(groups[0]["group"]["members"][1]["botId"], private.id);
        assert_eq!(
            f.store
                .list_groups_active_pg(&f.member)
                .await
                .unwrap()
                .len(),
            1
        );

        for (actor, second) in [(&f.outsider, &foreign.id), (&f.member, &foreign.id)] {
            let output = f
                .rpc(
                    actor,
                    "importGroups",
                    json!({
                        "groups": [{"name": "Other members", "botIds":[shared.id, second]}],
                    }),
                    StatusCode::OK,
                )
                .await;
            assert_eq!(output[0]["error"], "A group member bot was not found.");
        }

        sqlx::query(
            r#"INSERT INTO space_policies ("spaceId", "membersCreateBots", "updatedAt")
                       VALUES ($1, FALSE, now())"#,
        )
        .bind(f.member.space_id.as_str())
        .execute(&f.pool)
        .await
        .unwrap();
        let denied = f
            .rpc(
                &f.member,
                "duplicate",
                json!({"botId": shared.id}),
                StatusCode::FORBIDDEN,
            )
            .await;
        assert_eq!(
            denied["message"],
            "Only this Space's owner can create bots here"
        );
        f.rpc(
            &f.owner,
            "duplicate",
            json!({"botId": shared.id}),
            StatusCode::OK,
        )
        .await;
        let denied = f
            .rpc(
                &f.creator,
                "createFromTemplate",
                template.clone(),
                StatusCode::FORBIDDEN,
            )
            .await;
        assert_eq!(
            denied["message"],
            "Only this Space's owner can create bots here"
        );
        f.rpc(&f.owner, "createFromTemplate", template, StatusCode::OK)
            .await;
        let denied = f.rpc(&f.creator, "importMany", bulk, StatusCode::OK).await;
        assert_eq!(
            denied[0]["error"],
            "Only this Space's owner can create bots here"
        );
        let denied = f
            .rpc(
                &f.creator,
                "importCreate",
                json!({
                    "files": files, "name":"New import", "description":"", "importKey":"new-import",
                    "selection":{"instructions":["brief.md"],"memory":[],"skills":[]},
                }),
                StatusCode::FORBIDDEN,
            )
            .await;
        assert_eq!(
            denied["message"],
            "Only this Space's owner can create bots here"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_template_shares_use_creator_and_administrator_rules() {
    fixture(async |f| {
        let bot = f.bot(&f.creator, "Shareable", "private").await;
        f.remove_membership(&f.former).await;
        let draft = f.store.template_draft_pg(&f.creator, &bot.id, false).await.unwrap();
        let share = json!({
            "botId": bot.id, "summary": "A shared template", "fingerprint": template_fingerprint(&draft),
        });
        let unshare = json!({"botId": bot.id});

        for viewer in [&f.member, &f.owner] {
            assert!(matches!(f.store.template_draft_pg(viewer, &bot.id, true).await,
                Err(Bots2Err::Store(StoreError::Forbidden(SHARE_ONLY_CREATOR)))));
            for (procedure, input) in [("shareTemplate", share.clone()), ("unshareTemplate", unshare.clone())] {
                let denied = f.rpc(viewer, procedure, input, StatusCode::FORBIDDEN).await;
                assert_eq!(denied["message"], SHARE_ONLY_CREATOR);
            }
        }
        for viewer in [&f.former, &f.outsider] {
            unknown(f.store.template_draft_pg(viewer, &bot.id, true).await);
            f.rpc(viewer, "shareTemplate", share.clone(), StatusCode::NOT_FOUND).await;
            f.rpc(viewer, "unshareTemplate", unshare.clone(), StatusCode::NOT_FOUND).await;
        }

        let pending = f.rpc(&f.creator, "shareTemplate", share.clone(), StatusCode::OK).await;
        assert_eq!(pending["status"], "pending");
        let approve = json!({"decision":"approve", "id": pending["id"]});
        for (actor, status) in [(&f.member, StatusCode::FORBIDDEN), (&f.former, StatusCode::NOT_FOUND)] {
            f.rpc(actor, "templateShares", json!({"status":"pending"}), status).await;
            f.rpc(actor, "reviewTemplateShare", approve.clone(), status).await;
        }
        let listed = f.rpc(&f.outsider, "templateShares", json!({"status":"pending"}), StatusCode::OK).await;
        assert_eq!(listed[0]["id"], pending["id"]);
        let approved = f.rpc(&f.outsider, "reviewTemplateShare", approve, StatusCode::OK).await;
        assert_eq!(approved["status"], "approved");

        let template_id: String = sqlx::query_scalar(r#"SELECT "templateId" FROM bot_template_shares WHERE id = $1"#)
            .bind(pending["id"].as_str().unwrap())
            .fetch_one(&f.pool).await.unwrap();
        let created = f.rpc(&f.outsider, "createFromTemplate", json!({"templateId":template_id, "version":1}), StatusCode::OK).await;
        assert_eq!(created["bot"]["spaceId"], f.outsider.space_id.as_str());

        f.store.archive_bot_pg(&f.owner, &bot.id).await.unwrap();
        unknown(f.store.template_draft_pg(&f.creator, &bot.id, false).await);
        assert!(f.store.template_draft_pg(&f.creator, &bot.id, true).await.is_ok());
        f.rpc(&f.creator, "shareTemplate", share, StatusCode::NOT_FOUND).await;
        f.rpc(&f.creator, "unshareTemplate", unshare, StatusCode::OK).await;
        assert!(f.store.find_approved_template_pg(&f.outsider, &template_id).await.unwrap().is_none());
    }).await;
}

async fn blocked_by(pool: &PgPool, blocker: i32) -> i32 {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let waiting: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(pid) = waiting {
                return pid;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("transaction waits for the expected lock")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_write_holds_membership_until_commit() {
    fixture(async |f| {
        let bot = f.bot(&f.creator, "Shared", "shared").await;
        let mut bot_lock = f.pool.begin().await.unwrap();
        let blocker: i32 =
            sqlx::query_scalar("SELECT pg_backend_pid() FROM bots WHERE id = $1 FOR UPDATE")
                .bind(&bot.id)
                .fetch_one(&mut *bot_lock)
                .await
                .unwrap();
        let store = f.store.clone();
        let actor = f.member.clone();
        let bot_id = bot.id.clone();
        let archive = tokio::spawn(async move { store.archive_bot_pg(&actor, &bot_id).await });
        let writer = blocked_by(&f.pool, blocker).await;

        let pool = f.pool.clone();
        let actor = f.member.clone();
        let remove = tokio::spawn(async move {
            sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#)
                .bind(actor.space_id.as_str())
                .bind(actor.user_id.as_str())
                .execute(&pool)
                .await
                .unwrap();
        });
        blocked_by(&f.pool, writer).await;
        bot_lock.commit().await.unwrap();
        archive.await.unwrap().unwrap();
        remove.await.unwrap();

        unknown(f.store.get_bot2(&f.member, &bot.id, true).await);
        assert!(
            f.store
                .get_bot2(&f.creator, &bot.id, true)
                .await
                .unwrap()
                .archived_at
                .is_some()
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_database_failures_have_generic_rpc_errors() {
    fixture(async |f| {
        f.pool.close().await;
        let error = f
            .rpc(
                &f.creator,
                "listArchived",
                Value::Null,
                StatusCode::INTERNAL_SERVER_ERROR,
            )
            .await;
        assert_eq!(error["code"], "INTERNAL_SERVER_ERROR");
        assert_eq!(error["message"], "Internal Server Error");
    })
    .await;
}

#[test]
fn database_failure_retains_class_without_payload() {
    let err = Bots2Err::from(sqlx::Error::Protocol("fixture detail".into()));
    assert!(matches!(&err, Bots2Err::Db(class) if class == "database protocol"));
    let rpc = bots2_error(err);
    assert_eq!(rpc.status, 500);
    assert_eq!(rpc.message, "Internal Server Error");
}

#[tokio::test]
async fn memory_router_uses_current_membership_and_per_member_reads() {
    let store = Arc::new(InMemoryStore::new());
    let creator = actor("memory-creator", "memory-space");
    let peer = actor("memory-peer", "memory-space");
    store.seed_space(
        "memory-space",
        "Memory",
        &["memory-creator", "memory-peer"],
        true,
    );
    let make_bot =
        |name: &str, mode: &str| {
            store.create_bot(&creator, &serde_json::from_value(json!({
            "name": name, "conversationMode": mode, "instructions": "Fixture instructions",
        })).unwrap()).unwrap()
        };
    let shared = make_bot("Shared", "shared");
    let private = make_bot("Private", "private");
    let app = router(store.clone());
    let private_input = json!({"botId": private.id});

    let other_view = store.get_bot(&peer, &private.id).unwrap();
    assert_ne!(other_view.thread_id, private.thread_id);
    store
        .mark_unread(
            &peer,
            &serde_json::from_value(json!({"botId":shared.id})).unwrap(),
        )
        .unwrap();
    assert!(store.get_bot(&peer, &shared.id).unwrap().unread);
    assert!(!store.get_bot(&creator, &shared.id).unwrap().unread);
    call(
        app.clone(),
        &peer,
        "archive",
        private_input.clone(),
        StatusCode::FORBIDDEN,
    )
    .await;
    call(
        app.clone(),
        &creator,
        "archive",
        private_input.clone(),
        StatusCode::OK,
    )
    .await;
    let archived = call(
        app.clone(),
        &peer,
        "listArchived",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(archived[0]["threadId"], other_view.thread_id);

    store.seed_space("memory-space", "Memory", &["memory-peer"], true);
    for (procedure, input) in [
        ("restore", private_input),
        ("duplicate", json!({"botId":shared.id})),
        ("ensureWebhookSecret", json!({"botId":shared.id})),
        (
            "importPreview",
            json!({"files":[{"path":"brief.md","content":"# Brief"}]}),
        ),
    ] {
        call(
            app.clone(),
            &creator,
            procedure,
            input,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_encrypted_preview_uses_the_members_chat() {
    use rakazo_auth::{
        content_crypto::ContentLocation,
        content_rows::{ContentKeyRing, seal_message_blocks},
    };

    fixture(async |f| {
        let bot = f.bot(&f.creator, "Private", "private").await;
        let ring = || {
            Arc::new(
                ContentKeyRing::from_env(&|key| (key == "ENCRYPTION_KEY").then(|| "55".repeat(32)))
                    .unwrap(),
            )
        };
        let writer = PgStore::new(f.pool.clone()).with_content_ring(Some(ring()));
        let key = writer
            .ensure_current_key(f.creator.space_id.as_str())
            .await
            .unwrap()
            .unwrap();
        let location = ContentLocation {
            table: "messages".into(),
            column: "blocks".into(),
            row_id: crate::store_pg::unique_id("message"),
            owner: bot.thread_id.clone(),
        };
        let blocks = seal_message_blocks(
            &key,
            &location,
            &json!([{"kind":"text", "text":"Encrypted preview"}]),
        );
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "searchTokens")
                       VALUES ($1, $2, 1, 'user', $3, '{}')"#,
        )
        .bind(location.row_id)
        .bind(location.owner)
        .bind(blocks)
        .execute(&f.pool)
        .await
        .unwrap();

        let reader = PgBots2Store::new(Arc::new(
            PgStore::new(f.pool.clone()).with_content_ring(Some(ring())),
        ));
        let other = reader.get_bot2(&f.member, &bot.id, false).await.unwrap();
        assert_eq!(other.preview, "");
        let own = reader.get_bot2(&f.creator, &bot.id, false).await.unwrap();
        assert_eq!(own.preview, "Encrypted preview");
    })
    .await;
}
