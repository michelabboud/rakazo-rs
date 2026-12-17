//! Acceptance through the served RPC router, with PostgreSQL sessions and data.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgPool;
use support::{Area, ExpectedReply, Session, wait_for_blocked_requests, with_area};

const MISSING: &str = "Resource not found";
const LOCKED: &str = "Only this bot's creator or a Space owner can change this bot's settings.";
const PAUSED: &str = "This space is paused";

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn trusted_link_sites_are_account_scoped_and_durable() {
    with_area(false, async |mut area| {
        assert_eq!(sites(&area, &area.former, &area.primary).await, json!([]));
        area.revoke_former_membership().await;
        assert_eq!(sites(&area, &area.former, &area.other).await, json!([]));

        let first = area.rpc(
            Some(&area.owner),
            &area.primary,
            "trustedLinkSites/trust",
            json!({"url": "https://docs.zeta.example/first"}),
        );
        let second = area.rpc(
            Some(&area.owner),
            &area.other,
            "trustedLinkSites/trust",
            json!({"url": "https://www.zeta.example/second"}),
        );
        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.ok(), json!({"site": "zeta.example"}));
        assert_eq!(second.ok(), json!({"site": "zeta.example"}));
        assert_eq!(
            trust(&area, &area.owner, "https://docs.alice.github.io/path").await,
            json!({"site": "alice.github.io"})
        );
        assert_eq!(
            trust(&area, &area.member, "https://zeta.example").await,
            json!({"site": "zeta.example"})
        );

        let snapshot = async || trusted_rows(&area.pool).await;
        let before = snapshot().await;
        assert_eq!(before.as_array().expect("trusted rows").len(), 3);
        assert!(before.as_array().unwrap().iter().any(|row| {
            row["userId"] == area.owner.user_id && row["site"] == "alice.github.io"
        }));
        for (value, message) in [
            (
                json!({"url": "mailto:owner@example.com"}),
                "Not a web link.",
            ),
            (
                json!({"url": "https://example.com:bad/path"}),
                "Not a web link.",
            ),
            (json!({"url": ""}), "Input validation failed"),
        ] {
            area.rpc(
                Some(&area.owner),
                &area.primary,
                "trustedLinkSites/trust",
                value,
            )
            .await
            .error(400, "BAD_REQUEST", message);
        }
        area.rpc(
            Some(&area.owner),
            &area.primary,
            "trustedLinkSites/remove",
            json!({"site": ""}),
        )
        .await
        .error(400, "BAD_REQUEST", "Input validation failed");
        assert!(
            snapshot().await == before,
            "invalid inputs changed trusted sites"
        );

        area.restart();
        assert_eq!(
            sites(&area, &area.owner, &area.other).await,
            json!(["alice.github.io", "zeta.example"])
        );
        assert_eq!(
            sites(&area, &area.member, &area.primary).await,
            json!(["zeta.example"])
        );
        assert_eq!(sites(&area, &area.outsider, &area.other).await, json!([]));
        area.assert_refused(
            &[
                ("trustedLinkSites/list", Value::Null),
                (
                    "trustedLinkSites/trust",
                    json!({"url": "https://other.example"}),
                ),
                ("trustedLinkSites/remove", json!({"site": "zeta.example"})),
            ],
            async || trusted_rows(&area.pool).await,
        )
        .await;

        trust(&area, &area.member, "https://member.example").await;
        let snapshot = async || trusted_rows(&area.pool).await;
        // A site is a value, and an account's list follows its user across spaces.
        area.assert_scoped(
            &area.owner,
            &area.other,
            &[
                (
                    "trustedLinkSites/list",
                    Value::Null,
                    ExpectedReply::Ok(json!(["alice.github.io", "zeta.example"])),
                ),
                (
                    "trustedLinkSites/remove",
                    json!({"site": "member.example"}),
                    ExpectedReply::Ok(json!({"ok": true})),
                ),
            ],
            snapshot,
        )
        .await;
        area.assert_scoped(
            &area.member,
            &area.primary,
            &[
                (
                    "trustedLinkSites/list",
                    Value::Null,
                    ExpectedReply::Ok(json!(["member.example", "zeta.example"])),
                ),
                (
                    "trustedLinkSites/remove",
                    json!({"site": "alice.github.io"}),
                    ExpectedReply::Ok(json!({"ok": true})),
                ),
            ],
            snapshot,
        )
        .await;

        for _ in 0..2 {
            assert_eq!(
                area.rpc(
                    Some(&area.owner),
                    &area.other,
                    "trustedLinkSites/remove",
                    json!({"site": "zeta.example"})
                )
                .await
                .ok(),
                json!({"ok": true})
            );
        }
        assert_eq!(
            sites(&area, &area.owner, &area.primary).await,
            json!(["alice.github.io"])
        );
        assert_eq!(
            sites(&area, &area.member, &area.primary).await,
            json!(["member.example", "zeta.example"])
        );
        area.pause_primary().await;
        let before = snapshot().await;
        area.rpc(
            Some(&area.owner),
            &area.primary,
            "trustedLinkSites/list",
            Value::Null,
        )
        .await
        .error(403, "SPACE_PAUSED", PAUSED);
        area.rpc(
            Some(&area.owner),
            &area.primary,
            "trustedLinkSites/remove",
            json!({"site": "alice.github.io"}),
        )
        .await
        .error(403, "SPACE_PAUSED", PAUSED);
        assert!(
            snapshot().await == before,
            "paused calls changed trusted sites"
        );
        area.rpc(Some(&area.owner), &area.primary, "spaces/list", Value::Null)
            .await
            .ok();
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn scratchpad_is_durable_and_applies_member_and_locked_bot_rules() {
    with_area(false, async |mut area| {
        let shared = area.bot(&area.primary, &area.member, "shared", false).await;
        let private = area.bot(&area.primary, &area.owner, "private", false).await;
        let foreign = area.bot(&area.other, &area.outsider, "shared", false).await;
        let archived = area.bot(&area.primary, &area.owner, "shared", true).await;
        assert_eq!(
            list(&area, &area.former, json!({"botId": shared})).await,
            json!([])
        );
        area.revoke_former_membership().await;

        let item = add(
            &area,
            &area.owner,
            json!({"botId": shared, "title": "  Plan  ", "notes": "  details \n"}),
        )
        .await;
        let id = &item["id"];
        assert_eq!(item["botId"], shared);
        assert_eq!(item["title"], "Plan");
        assert_eq!(item["notes"], "details");
        assert_eq!(item["status"], "open");
        assert_ms(&item["createdAt"]);
        assert_eq!(item["updatedAt"], item["createdAt"]);
        let parked = add(
            &area,
            &area.member,
            json!({"botId": shared, "title": "Parked", "status": "parked"}),
        )
        .await;
        let done = add(
            &area,
            &area.member,
            json!({"botId": shared, "title": "Done", "status": "done"}),
        )
        .await;
        // Give these rows different stored instants, independently of the host clock.
        for (item_id, stamp) in [
            (&parked["id"], "2001-01-01T00:00:00.100Z"),
            (id, "2002-01-01T00:00:00.100Z"),
        ] {
            sqlx::query(
                r#"UPDATE scratchpad_items SET "updatedAt" = $2::text::timestamptz WHERE id = $1"#,
            )
            .bind(item_id.as_str().unwrap())
            .bind(stamp)
            .execute(&area.pool)
            .await
            .unwrap();
        }
        assert_eq!(
            ids(&list(&area, &area.member, json!({"botId": shared})).await),
            vec![id.clone(), parked["id"].clone()]
        );
        assert_eq!(
            ids(&list(
                &area,
                &area.member,
                json!({"botId": shared, "status": "done"})
            )
            .await),
            vec![done["id"].clone()]
        );
        assert_eq!(
            list(
                &area,
                &area.member,
                json!({"botId": shared, "includeDone": true})
            )
            .await
            .as_array()
            .unwrap()
            .len(),
            3
        );

        let member_note = add(
            &area,
            &area.member,
            json!({"botId": private, "title": "Member note", "conversationMode": "private"}),
        )
        .await;
        let owner_note = add(
            &area,
            &area.owner,
            json!({"botId": private, "title": "Owner note"}),
        )
        .await;
        assert_eq!(
            list(&area, &area.member, json!({"botId": private})).await,
            json!([member_note])
        );
        assert_eq!(
            list(&area, &area.owner, json!({"botId": private})).await,
            json!([owner_note])
        );
        let mut threads: Vec<String> = sqlx::query_scalar(
            r#"SELECT "memberUserId" FROM threads
            WHERE "spaceId" = $1 AND "memberBotId" = $2"#,
        )
        .bind(&area.primary)
        .bind(&private)
        .fetch_all(&area.pool)
        .await
        .unwrap();
        let mut members = vec![area.owner.user_id.clone(), area.member.user_id.clone()];
        members.sort();
        threads.sort();
        assert_eq!(
            threads, members,
            "private bots provision one chat per member"
        );

        let updated = area
            .rpc(
                Some(&area.member),
                &area.primary,
                "scratchpad/update",
                json!({"itemId": id, "title": " Plan revised ", "status": "parked"}),
            )
            .await
            .ok();
        assert_eq!(updated["title"], "Plan revised");
        assert_eq!(updated["status"], "parked");
        assert_eq!(updated["notes"], "details");
        assert_eq!(updated["createdAt"], item["createdAt"]);
        assert_ms(&updated["updatedAt"]);

        // Hide an existing shared item by switching the bot's mode. Interpret its
        // edit rights under the locked current mode, even for a known item ID.
        sqlx::query(r#"UPDATE bots SET "conversationMode" = 'private' WHERE id = $1"#)
            .bind(&shared)
            .execute(&area.pool)
            .await
            .unwrap();
        area.restart();
        assert_eq!(
            list(
                &area,
                &area.owner,
                json!({"botId": shared, "includeDone": true})
            )
            .await,
            json!([])
        );
        assert_eq!(
            list(&area, &area.member, json!({"botId": private})).await,
            json!([member_note])
        );
        let before = scratch_state(&area.pool).await;
        assert!(before["items"].as_array().unwrap().iter().any(|row| {
            row["id"] == *id && row["spaceId"] == area.primary && row["title"] == "Plan revised"
        }));

        let calls = [
            ("scratchpad/list", json!({"botId": shared})),
            (
                "scratchpad/create",
                json!({"botId": shared, "title": "Denied"}),
            ),
            (
                "scratchpad/update",
                json!({"itemId": id, "title": "Denied"}),
            ),
            ("scratchpad/remove", json!({"itemId": id})),
        ];
        area.assert_refused(&calls, async || scratch_state(&area.pool).await)
            .await;
        let foreign_calls = calls.clone().map(|(procedure, input)| {
            (
                procedure,
                input,
                ExpectedReply::Error(404, "NOT_FOUND", MISSING),
            )
        });
        area.assert_scoped(&area.owner, &area.other, &foreign_calls, async || {
            scratch_state(&area.pool).await
        })
        .await;
        for bot in [foreign, archived] {
            area.rpc(
                Some(&area.owner),
                &area.primary,
                "scratchpad/list",
                json!({"botId": bot}),
            )
            .await
            .error(404, "NOT_FOUND", MISSING);
            area.rpc(
                Some(&area.owner),
                &area.primary,
                "scratchpad/create",
                json!({"botId": bot, "title": "Denied"}),
            )
            .await
            .error(404, "NOT_FOUND", MISSING);
        }
        for (procedure, input) in [
            (
                "scratchpad/update",
                json!({"itemId": member_note["id"], "title": "Denied"}),
            ),
            ("scratchpad/remove", json!({"itemId": member_note["id"]})),
        ] {
            area.rpc(Some(&area.owner), &area.primary, procedure, input.clone())
                .await
                .error(404, "NOT_FOUND", MISSING);
            area.rpc(Some(&area.owner), &area.other, procedure, input)
                .await
                .error(404, "NOT_FOUND", MISSING);
        }
        area.rpc(
            Some(&area.member),
            &area.primary,
            "scratchpad/create",
            json!({"botId": shared, "title": "Old draft", "conversationMode": "shared"}),
        )
        .await
        .error(
            409,
            "CHAT_MOVED",
            "This chat changed. Open it again to send.",
        );
        area.rpc(
            Some(&area.member),
            &area.primary,
            "scratchpad/create",
            json!({"botId": shared, "title": "  "}),
        )
        .await
        .error(400, "BAD_REQUEST", "Input validation failed");
        area.rpc(
            Some(&area.member),
            &area.primary,
            "scratchpad/update",
            json!({"itemId": id, "status": "blocked"}),
        )
        .await
        .error(400, "BAD_REQUEST", "Input validation failed");

        assert!(
            scratch_state(&area.pool).await == before,
            "refused operations changed scratchpad items"
        );

        // Owner-created private bot with a shared item from its former mode.
        let historical = support::fixture_id("scratch");
        sqlx::query(
            r#"INSERT INTO scratchpad_items (id, "spaceId", "botId", "userId", title, "updatedAt")
                       VALUES ($1, $2, $3, $4, 'Shared earlier', now())"#,
        )
        .bind(&historical)
        .bind(&area.primary)
        .bind(&private)
        .bind(&area.member.user_id)
        .execute(&area.pool)
        .await
        .unwrap();
        let with_history = scratch_state(&area.pool).await;
        area.assert_scoped(
            &area.member,
            &area.primary,
            &[
                (
                    "scratchpad/update",
                    json!({"itemId": historical, "title": "Denied"}),
                    ExpectedReply::Error(403, "FORBIDDEN", LOCKED),
                ),
                (
                    "scratchpad/remove",
                    json!({"itemId": historical}),
                    ExpectedReply::Error(403, "FORBIDDEN", LOCKED),
                ),
            ],
            async || scratch_state(&area.pool).await,
        )
        .await;
        assert_eq!(
            with_history["items"].as_array().unwrap().len(),
            before["items"].as_array().unwrap().len() + 1
        );

        sqlx::query(
            r#"UPDATE space_members SET role = 'member, owner'
                       WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&area.primary)
        .bind(&area.owner.user_id)
        .execute(&area.pool)
        .await
        .unwrap();
        for (session, item_id) in [
            (&area.owner, json!(historical)),
            (&area.member, parked["id"].clone()),
            (&area.member, member_note["id"].clone()),
            (&area.owner, id.clone()),
        ] {
            assert_eq!(
                area.rpc(
                    Some(session),
                    &area.primary,
                    "scratchpad/remove",
                    json!({"itemId": item_id})
                )
                .await
                .ok(),
                json!({"ok": true})
            );
        }
        assert_eq!(
            list(&area, &area.member, json!({"botId": private})).await,
            json!([])
        );
        assert_eq!(
            list(&area, &area.owner, json!({"botId": private})).await,
            json!([owner_note])
        );
        area.pause_primary().await;
        let before = scratch_state(&area.pool).await;
        area.rpc(
            Some(&area.owner),
            &area.primary,
            "scratchpad/list",
            json!({"botId": private}),
        )
        .await
        .error(403, "SPACE_PAUSED", PAUSED);
        area.rpc(
            Some(&area.owner),
            &area.primary,
            "scratchpad/create",
            json!({"botId": private, "title": "Paused"}),
        )
        .await
        .error(403, "SPACE_PAUSED", PAUSED);
        assert!(
            scratch_state(&area.pool).await == before,
            "paused calls changed scratchpad rows"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn list_calls_do_not_wait_on_row_updates_and_private_threads_are_idempotent() {
    with_area(false, async |area| {
        let bot = area.bot(&area.primary, &area.owner, "private", false).await;
        let mut holder = area.pool.begin().await.expect("begin row lock fixture");
        for (lock, id) in [
            ("SELECT id FROM spaces WHERE id = $1 FOR NO KEY UPDATE", &area.primary),
            (r#"SELECT id FROM space_members WHERE "userId" = $1 AND "spaceId" = $2 FOR NO KEY UPDATE"#, &area.member.user_id),
            ("SELECT id FROM bots WHERE id = $1 FOR NO KEY UPDATE", &bot),
        ] {
            let query = sqlx::query(lock).bind(id);
            let query = if id == &area.member.user_id { query.bind(&area.primary) } else { query };
            query.fetch_one(&mut *holder).await.expect("hold fixture row lock");
        }
        let (first, second, trusted) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                list(&area, &area.member, json!({"botId": bot})),
                list(&area, &area.member, json!({"botId": bot})),
                sites(&area, &area.member, &area.primary),
            )
        }).await.expect("list calls should finish while the row locks are held");
        for reply in [first, second, trusted] {
            assert_eq!(reply, json!([]));
        }
        holder.rollback().await.expect("release fixture row locks");
        let count: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM threads WHERE "spaceId" = $1 AND "memberBotId" = $2 AND "memberUserId" = $3"#,
        )
        .bind(&area.primary).bind(bot).bind(&area.member.user_id)
        .fetch_one(&area.pool).await.expect("count private threads");
        assert_eq!(count, 1);
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn scratchpad_create_checks_mode_again_after_waiting() {
    with_area(false, async |area| {
        let bot = area.bot(&area.primary, &area.owner, "shared", false).await;
        let mut change = area.pool.begin().await.expect("begin mode change");
        sqlx::query(r#"UPDATE bots SET "conversationMode" = 'private' WHERE id = $1"#)
            .bind(&bot).execute(&mut *change).await.expect("hold bot mode change");
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *change).await.expect("mode change backend");
        let create = area.rpc(Some(&area.member), &area.primary, "scratchpad/create",
            json!({"botId": bot, "title": "Draft without an explicit mode"}));
        tokio::pin!(create);
        tokio::select! {
            reply = &mut create => panic!("create finished before the mode change committed ({})", reply.status),
            () = wait_for_blocked_requests(&area.pool, holder, 1) => {}
        }
        change.commit().await.expect("commit mode change");
        create.await.error(409, "CHAT_MOVED", "This chat changed. Open it again to send.");
        assert_eq!(scratch_state(&area.pool).await["items"], json!([]));
    }).await;
}

async fn sites(area: &Area, session: &Session, space: &str) -> Value {
    area.rpc(Some(session), space, "trustedLinkSites/list", Value::Null)
        .await
        .ok()
}

async fn trust(area: &Area, session: &Session, url: &str) -> Value {
    area.rpc(
        Some(session),
        &area.primary,
        "trustedLinkSites/trust",
        json!({"url": url}),
    )
    .await
    .ok()
}

async fn trusted_rows(pool: &PgPool) -> Value {
    sqlx::query_scalar(
        r#"SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]') FROM trusted_link_sites t"#,
    )
    .fetch_one(pool)
    .await
    .expect("read trusted site rows")
}

async fn scratch_state(pool: &PgPool) -> Value {
    sqlx::query_scalar(
        r#"SELECT jsonb_build_object(
            'items', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY id), '[]') FROM scratchpad_items s),
            'threads', (SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY id), '[]') FROM threads t))"#,
    )
    .fetch_one(pool)
    .await
    .expect("read scratchpad fixture state")
}

async fn list(area: &Area, session: &Session, input: Value) -> Value {
    area.rpc(Some(session), &area.primary, "scratchpad/list", input)
        .await
        .ok()
}

async fn add(area: &Area, session: &Session, input: Value) -> Value {
    area.rpc(Some(session), &area.primary, "scratchpad/create", input)
        .await
        .ok()
}

fn ids(items: &Value) -> Vec<Value> {
    items
        .as_array()
        .expect("scratchpad items")
        .iter()
        .map(|row| row["id"].clone())
        .collect()
}

fn assert_ms(value: &Value) {
    let iso = value.as_str().expect("scratchpad timestamp");
    let instant = chrono::DateTime::parse_from_rfc3339(iso).expect("valid ISO time");
    assert_eq!(
        iso,
        instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    );
}
