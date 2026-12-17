//! Contract for the boards and tickets PostgreSQL cutover.
//! TS references: routes/boards.ts, routes/context.ts, artifacts/board.ts,
//! tasks/ticket-tools.ts, tasks/ticket-changes.ts, and their tests.

mod support;

#[path = "pg_tickets/updates.rs"]
mod updates;
#[path = "pg_tickets/validation.rs"]
mod validation;
#[path = "pg_tickets/wakes.rs"]
mod wake_cases;

use std::{
    panic::{AssertUnwindSafe, resume_unwind},
    time::Duration,
};

use futures_util::{FutureExt, future::join_all};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgListener};
use support::{Area, ExpectedReply, Reply, Session, wait_for_blocked_requests, with_area};

const CONCURRENT_CALLS: usize = 8;
const NOTICE_WAIT: Duration = Duration::from_secs(10);
const REFUSAL_FENCE: &str = "rakazo_ticket_acceptance_fence";
const MISSING: &str = "Resource not found";
const PREFIX_FIXED: &str = "Cannot change the ticket prefix once tickets exist.";
const FIXED_UPDATED_AT: &str = "2002-01-01T00:00:00.123Z";
const OLDER_UPDATED_AT: &str = "2001-01-01T00:00:00.123Z";

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn boards_and_ticket_numbers_survive_concurrency_and_restart() {
    with_tickets(false, async |mut area| {
        enable_board(&area, &area.owner).await;
        assert_eq!(count(&area.pool, "SELECT count(*) FROM boards").await, 0);

        // board.postgres.test.ts opens a space for the first time concurrently.
        let opened = join_all((0..CONCURRENT_CALLS).map(|index| {
            let method = if index % 2 == 0 {
                "boards/get"
            } else {
                "boards/list"
            };
            owner_call(&area, method, Value::Null)
        }))
        .await;
        let board = opened[0].clone();
        for (index, result) in opened.into_iter().enumerate() {
            let row = if index % 2 == 0 {
                result
            } else {
                assert_eq!(result.as_array().expect("board list").len(), 1);
                result[0].clone()
            };
            assert_eq!(row["id"], board["id"]);
            assert_eq!(row["spaceId"], area.primary);
            assert_eq!(row["name"], "Primary Space");
            assert_eq!(row["ticketPrefix"], "RAK");
        }
        assert_eq!(count(&area.pool, "SELECT count(*) FROM boards").await, 1);
        let updated = owner_call(
            &area,
            "boards/rename",
            json!({"name": "  Launch  ", "ticketPrefix": "ops"}),
        )
        .await;
        assert_eq!(updated["name"], "Launch");
        assert_eq!(updated["ticketPrefix"], "OPS");

        let bot = area.bot(&area.primary, &area.owner, "shared", false).await;
        let created = join_all((0..CONCURRENT_CALLS).map(|index| {
            owner_call(
                &area,
                "tickets/create",
                json!({"boardId": board["id"], "assigneeBotId": bot,
                "title": format!("  Work item {index}  ")}),
            )
        }))
        .await;
        let mut numbers = Vec::new();
        for (index, ticket) in created.iter().enumerate() {
            let number = ticket["number"].as_u64().expect("ticket number");
            numbers.push(number);
            assert_eq!(ticket["title"], format!("Work item {index}"));
            assert_eq!(ticket["ref"], format!("OPS-{number}"));
            assert_eq!(ticket["boardId"], board["id"]);
            assert_eq!(ticket["status"], "todo");
            assert_eq!(ticket["priority"], "normal");
            assert_eq!(ticket["assigneeBotId"], bot);
            assert_eq!(ticket["createdByUserId"], area.owner.user_id);
            assert!(ticket["createdByBotId"].is_null());
        }
        numbers.sort_unstable();
        assert_eq!(numbers, (1..=CONCURRENT_CALLS as u64).collect::<Vec<_>>());
        assert_eq!(
            count(&area.pool, "SELECT count(*) FROM tickets").await,
            CONCURRENT_CALLS as i64
        );

        area.restart();
        let renamed = owner_call(
            &area,
            "boards/rename",
            json!({"name": "Delivery", "ticketPrefix": "ops"}),
        )
        .await;
        assert_eq!(renamed["id"], board["id"]);
        assert_eq!(renamed["ticketPrefix"], "OPS");
        assert_eq!(renamed["name"], "Delivery");
        owner_reply(
            &area,
            "boards/rename",
            json!({"name": "Denied", "ticketPrefix": "NEW"}),
        )
        .await
        .error(400, "BAD_REQUEST", PREFIX_FIXED);
        assert_eq!(owner_call(&area, "boards/get", Value::Null).await, renamed);

        let ticket = &created[0];
        for lookup in [
            json!({"id": ticket["id"]}),
            json!({"ref": lower_ref(ticket)}),
        ] {
            assert_eq!(owner_call(&area, "tickets/get", lookup).await, *ticket);
        }
        assert_eq!(
            owner_call(&area, "tickets/list", json!({})).await["tickets"]
                .as_array()
                .unwrap()
                .len(),
            CONCURRENT_CALLS
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn first_ticket_commit_fixes_prefix_before_waiting_rename() {
    with_tickets(false, async |mut area| {
        enable_board(&area, &area.owner).await;
        let board = owner_call(&area, "boards/get", Value::Null).await;
        let bot = area.bot(&area.primary, &area.owner, "shared", false).await;

        // Queue create and then rename on the same board. Both use the served
        // routes. The second writer has to see the first ticket after waiting.
        let mut lock = area.pool.begin().await.expect("hold the board row");
        sqlx::query("SELECT id FROM boards WHERE id = $1 FOR UPDATE")
            .bind(board["id"].as_str().unwrap()).fetch_one(&mut *lock).await.unwrap();
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *lock).await.unwrap();
        {
            let create = owner_reply(&area, "tickets/create", json!({"title": "First", "assigneeBotId": bot}));
            tokio::pin!(create);
            tokio::select! {
                reply = &mut create => panic!("create finished before the board write lock was released ({})", reply.status),
                () = wait_for_blocked_requests(&area.pool, holder, 1) => {}
            }
            // A timeout can indicate a second checkout inside a transaction.
            // The holder, create, rename and lock probe use all four connections.
            let rename = owner_reply(&area, "boards/rename", json!({"name": "Denied", "ticketPrefix": "OPS"}));
            tokio::pin!(rename);
            tokio::select! {
                reply = &mut rename => panic!("rename finished before the board write lock was released ({})", reply.status),
                () = wait_for_blocked_requests(&area.pool, holder, 2) => {}
            }
            lock.commit().await.expect("release the board row");
            let (created, refused) = tokio::join!(create, rename);
            assert_eq!(created.ok()["ref"], "RAK-1");
            refused.error(400, "BAD_REQUEST", PREFIX_FIXED);
        }
        area.restart();
        let reopened = owner_call(&area, "boards/get", Value::Null).await;
        for field in ["id", "spaceId", "name", "ticketPrefix", "createdAt"] {
            assert_eq!(reopened[field], board[field], "board {field} after refused rename");
        }
        let ticket = owner_call(&area, "tickets/get", json!({"ref": "RAK-1"})).await;
        assert_eq!(ticket["number"], 1);
        assert_eq!(count(&area.pool, "SELECT count(*) FROM tickets").await, 1);
        assert_eq!(count(&area.pool, r#"SELECT "nextNumber"::bigint FROM boards"#).await, 2);
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn tickets_filter_in_scope_and_search_metacharacters_literally() {
    with_tickets(false, async |mut area| {
        enable_board(&area, &area.owner).await;
        let bot = area.bot(&area.primary, &area.owner, "shared", false).await;
        let other_bot = area.bot(&area.primary, &area.owner, "shared", false).await;
        let percent = make_ticket(&area, &bot, "Progress 100%", None).await;
        let underscore = make_ticket(&area, &other_bot, "Find the key", Some("KEY_NAME")).await;
        let slash = make_ticket(&area, &bot, r"Read C:\Temp", None).await;
        let plain = make_ticket(&area, &bot, "Progress 100x keyXname C:Temp", None).await;
        let done = make_ticket(&area, &bot, "Done", None).await;
        let closed = make_ticket(&area, &other_bot, "Closed", None).await;
        let archived = make_ticket(&area, &bot, "Archived", None).await;

        for (ticket, status) in [
            (&underscore, "doing"),
            (&slash, "doing"),
            (&done, "done"),
            (&closed, "closed"),
            (&archived, "doing"),
        ] {
            owner_call(
                &area,
                "tickets/move",
                json!({"id": ticket["id"], "status": status}),
            )
            .await;
        }
        owner_call(
            &area,
            "tickets/update",
            json!({"id": archived["id"], "archived": true}),
        )
        .await;

        for ticket in [
            &percent,
            &underscore,
            &slash,
            &plain,
            &done,
            &closed,
            &archived,
        ] {
            set_updated_at(&area, ticket, OLDER_UPDATED_AT).await;
        }
        for ticket in [&percent, &slash] {
            set_updated_at(&area, ticket, FIXED_UPDATED_AT).await;
        }
        let tied = ids_in_desc_order(&area, &[id(&percent), id(&slash)]).await;
        let remaining = ids_in_desc_order(
            &area,
            &[id(&underscore), id(&plain), id(&done), id(&closed)],
        )
        .await;
        let mut board_order = tied.clone();
        board_order.extend(remaining);
        let mut open_order = tied;
        open_order.extend(ids_in_desc_order(&area, &[id(&underscore), id(&plain)]).await);

        area.restart();
        for (query, expected) in [
            (json!({}), board_order.clone()),
            (json!({"scope": "board"}), board_order),
            (json!({"scope": "open"}), open_order),
            (json!({"scope": "open", "status": "done"}), vec![]),
            (
                json!({"scope": "board", "status": "done", "assigneeBotId": bot}),
                vec![id(&done).to_owned()],
            ),
            (
                json!({"scope": "open", "status": "doing", "assigneeBotId": bot}),
                vec![id(&slash).to_owned()],
            ),
            (
                json!({"scope": "open", "status": "doing", "assigneeBotId": other_bot}),
                vec![id(&underscore).to_owned()],
            ),
            (
                json!({"scope": "archived", "status": "doing", "assigneeBotId": bot}),
                vec![id(&archived).to_owned()],
            ),
            (
                json!({"scope": "archived", "assigneeBotId": other_bot}),
                vec![],
            ),
            (json!({"q": "%"}), vec![id(&percent).to_owned()]),
            (json!({"q": "_"}), vec![id(&underscore).to_owned()]),
            (json!({"q": "\\"}), vec![id(&slash).to_owned()]),
            (
                json!({"q": "  kEy_NaMe  "}),
                vec![id(&underscore).to_owned()],
            ),
        ] {
            let result = owner_call(&area, "tickets/list", query).await;
            let actual = result["tickets"]
                .as_array()
                .expect("ticket list")
                .iter()
                .map(id)
                .collect::<Vec<_>>();
            assert_eq!(actual, expected);
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn board_gate_access_and_ticket_errors_match_the_reference() {
    with_tickets(false, async |mut area| {
        let own = area.bot(&area.primary, &area.owner, "shared", false).await;
        let archived = area.bot(&area.primary, &area.owner, "shared", true).await;
        let foreign = area.bot(&area.other, &area.owner, "shared", false).await;
        let member_bot = area.bot(&area.primary, &area.member, "shared", false).await;

        for (procedure, input) in all_routes(&own, "missing-ticket") {
            owner_reply(&area, procedure, input)
                .await
                .error(404, "NOT_FOUND", "Not Found");
        }
        assert_eq!(count(&area.pool, "SELECT count(*) FROM boards").await, 0);
        assert_eq!(count(&area.pool, "SELECT count(*) FROM tickets").await, 0);
        enable_board(&area, &area.owner).await;
        enable_board(&area, &area.former).await;
        let board = owner_call(&area, "boards/get", Value::Null).await;
        assert_eq!(
            area.rpc(Some(&area.former), &area.primary, "boards/get", Value::Null)
                .await
                .ok(),
            board
        );
        area.revoke_former_membership().await;
        let other_board = area
            .rpc(Some(&area.former), &area.other, "boards/get", Value::Null)
            .await
            .ok();
        assert_ne!(board["id"], other_board["id"]);
        area.rpc(Some(&area.member), &area.primary, "boards/get", Value::Null)
            .await
            .error(404, "NOT_FOUND", "Not Found");

        let own_ticket = make_ticket(&area, &own, "Belongs to this board", None).await;
        let other_ticket = area
            .rpc(
                Some(&area.owner),
                &area.other,
                "tickets/create",
                json!({"assigneeBotId": foreign, "title": "Other board"}),
            )
            .await
            .ok();
        area.restart();
        let mut listener = PgListener::connect_with(&area.pool)
            .await
            .expect("connect refusal listener");
        listener
            .listen("rakazo_events")
            .await
            .expect("listen for board signals");
        listener
            .listen(REFUSAL_FENCE)
            .await
            .expect("listen for refusal fence");
        let snapshot = async || ticket_rows(&area.pool).await;
        area.assert_refused(&all_routes(&own, id(&own_ticket)), snapshot)
            .await;
        area.assert_scoped(
            &area.owner,
            &area.other,
            &[
                (
                    "tickets/list",
                    json!({}),
                    ExpectedReply::Ok(json!({"tickets": [other_ticket]})),
                ),
                (
                    "tickets/list",
                    json!({"boardId": board["id"]}),
                    ExpectedReply::Error(400, "BAD_REQUEST", "Unknown board."),
                ),
                (
                    "tickets/get",
                    json!({"id": own_ticket["id"]}),
                    ExpectedReply::Error(404, "NOT_FOUND", MISSING),
                ),
                (
                    "tickets/comments",
                    json!({"ticketId": own_ticket["id"]}),
                    ExpectedReply::Error(404, "NOT_FOUND", MISSING),
                ),
                (
                    "tickets/update",
                    json!({"id": own_ticket["id"], "title": "Denied"}),
                    ExpectedReply::Error(400, "BAD_REQUEST", "Ticket not found."),
                ),
                (
                    "tickets/move",
                    json!({"id": own_ticket["id"], "status": "doing"}),
                    ExpectedReply::Error(400, "BAD_REQUEST", "Ticket not found."),
                ),
                (
                    "tickets/comment",
                    json!({"ticketId": own_ticket["id"], "body": "Denied"}),
                    ExpectedReply::Error(400, "BAD_REQUEST", "Ticket not found."),
                ),
                (
                    "tickets/create",
                    json!({"assigneeBotId": own, "title": "Denied"}),
                    ExpectedReply::Error(404, "NOT_FOUND", MISSING),
                ),
            ],
            snapshot,
        )
        .await;
        enable_board(&area, &area.member).await;
        // Members with the lab can edit tickets, but only a bot owner can assign their bot.
        area.assert_scoped(
            &area.member,
            &area.primary,
            &[
                (
                    "tickets/update",
                    json!({"id": own_ticket["id"], "assigneeBotId": own}),
                    ExpectedReply::Error(400, "BAD_REQUEST", "Unknown bot."),
                ),
                (
                    "tickets/create",
                    json!({"title": "Denied", "assigneeBotId": own}),
                    ExpectedReply::Error(400, "BAD_REQUEST", "Unknown bot."),
                ),
            ],
            snapshot,
        )
        .await;
        let before = snapshot().await;
        for (procedure, input, status, code, message) in [
            (
                "tickets/list",
                json!({"boardId": other_board["id"]}),
                400,
                "BAD_REQUEST",
                "Unknown board.",
            ),
            (
                "tickets/create",
                json!({"boardId": other_board["id"], "title": "Denied", "assigneeBotId": own}),
                400,
                "BAD_REQUEST",
                "Unknown board.",
            ),
            (
                "tickets/create",
                json!({"title": "Denied", "assigneeBotId": member_bot}),
                400,
                "BAD_REQUEST",
                "Unknown bot.",
            ),
            (
                "tickets/update",
                json!({"id": own_ticket["id"], "assigneeBotId": member_bot}),
                400,
                "BAD_REQUEST",
                "Unknown bot.",
            ),
            (
                "tickets/create",
                json!({"title": "Denied", "assigneeBotId": archived}),
                404,
                "NOT_FOUND",
                MISSING,
            ),
            (
                "tickets/update",
                json!({"id": own_ticket["id"], "assigneeBotId": foreign}),
                404,
                "NOT_FOUND",
                MISSING,
            ),
            (
                "tickets/get",
                json!({"ref": "WRONG-1"}),
                400,
                "BAD_REQUEST",
                "Invalid ticket reference.",
            ),
            (
                "tickets/get",
                json!({"ref": "RAK-2147483648"}),
                400,
                "BAD_REQUEST",
                "Invalid ticket reference.",
            ),
            (
                "tickets/get",
                json!({"ref": "RAK-999"}),
                404,
                "NOT_FOUND",
                MISSING,
            ),
            (
                "tickets/get",
                json!({"id": other_ticket["id"]}),
                404,
                "NOT_FOUND",
                MISSING,
            ),
            (
                "tickets/comments",
                json!({"ticketId": other_ticket["id"]}),
                404,
                "NOT_FOUND",
                MISSING,
            ),
            (
                "tickets/comment",
                json!({"ticketId": other_ticket["id"], "body": "Denied"}),
                400,
                "BAD_REQUEST",
                "Ticket not found.",
            ),
            (
                "tickets/update",
                json!({"id": other_ticket["id"], "title": "Denied"}),
                400,
                "BAD_REQUEST",
                "Ticket not found.",
            ),
            (
                "tickets/move",
                json!({"id": other_ticket["id"], "status": "doing"}),
                400,
                "BAD_REQUEST",
                "Ticket not found.",
            ),
            (
                "tickets/get",
                json!({"id": own_ticket["id"], "ref": "RAK-1"}),
                400,
                "BAD_REQUEST",
                "Input validation failed",
            ),
        ] {
            owner_reply(&area, procedure, input)
                .await
                .error(status, code, message);
        }
        assert!(
            ticket_rows(&area.pool).await == before,
            "refused operations changed ticket data"
        );
        assert_no_board_signal(&area, &mut listener).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn deployment_board_gate_overrides_missing_account_lab() {
    with_tickets(true, async |mut area| {
        let board = owner_call(&area, "boards/get", Value::Null).await;
        let bot = area.bot(&area.primary, &area.owner, "shared", false).await;
        let ticket = make_ticket(&area, &bot, "Deployment board", None).await;
        area.restart();
        assert_eq!(
            owner_call(&area, "boards/get", Value::Null).await["id"],
            board["id"]
        );
        assert_eq!(
            owner_call(&area, "tickets/get", json!({"id": ticket["id"]})).await,
            ticket
        );
        assert_eq!(wakes(&area, &area.owner, &bot).await, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ticket_changes_publish_and_only_eligible_assignments_wake() {
    with_tickets(false, async |mut area| {
        enable_board(&area, &area.owner).await;
        enable_board(&area, &area.member).await;
        let bot = area.bot(&area.primary, &area.owner, "shared", false).await;
        let next = area.bot(&area.primary, &area.owner, "shared", false).await;
        let third = area.bot(&area.primary, &area.owner, "shared", false).await;
        let mut listener = PgListener::connect_with(&area.pool).await.expect("connect board listener");
        listener.listen("rakazo_events").await.expect("listen for realtime changes");

        let ticket = make_ticket(&area, &bot, "Test wakes", Some("Initial description")).await;
        board_notice(&mut listener, &area.primary).await;
        assert_eq!(wakes(&area, &area.owner, &bot).await, 1);
        let edited = owner_call(&area, "tickets/update", json!({"id": ticket["id"],
            "title": "Updated ticket", "description": null, "priority": null, "assigneeBotId": bot})).await;
        assert_eq!(edited["title"], "Updated ticket");
        assert!(edited["description"].is_null());
        assert_eq!(edited["priority"], "normal");
        board_notice(&mut listener, &area.primary).await;
        assert_eq!(wakes(&area, &area.owner, &bot).await, 1);

        set_updated_at(&area, &ticket, FIXED_UPDATED_AT).await;
        assert_eq!(owner_call(&area, "tickets/get", json!({"id": ticket["id"]})).await["updatedAt"], FIXED_UPDATED_AT);
        let comment = owner_call(&area, "tickets/comment", json!({"ticketId": ticket["id"], "body": " First comment "})).await;
        board_notice(&mut listener, &area.primary).await;
        assert_eq!(comment["body"], "First comment");
        assert_eq!(comment["ticketId"], ticket["id"]);
        assert_eq!(comment["authorUserId"], area.owner.user_id);
        assert_eq!(comment["authorName"], "Owner");
        assert!(comment["authorBotId"].is_null());
        let after_comment = owner_call(&area, "tickets/get", json!({"id": ticket["id"]})).await;
        assert!(instant(&after_comment["updatedAt"]) > instant(&json!(FIXED_UPDATED_AT)));
        assert_eq!(wakes(&area, &area.owner, &bot).await, 1);
        let second = area.rpc(Some(&area.member), &area.primary, "tickets/comment",
            json!({"ticketId": ticket["id"], "body": "Member comment"})).await.ok();
        board_notice(&mut listener, &area.primary).await;
        assert_eq!(second["authorName"], "Member");
        sqlx::query(r#"UPDATE ticket_comments SET "createdAt" = $2::text::timestamptz WHERE id = $1"#)
            .bind(id(&comment)).bind(FIXED_UPDATED_AT).execute(&area.pool).await.unwrap();
        area.restart();
        let comments = owner_call(&area, "tickets/comments", json!({"ticketId": ticket["id"]})).await;
        assert_eq!(comments[0]["id"], comment["id"]);
        assert_eq!(comments[1], second);
        assert_eq!(comments.as_array().unwrap().len(), 2);

        let completed = owner_call(&area, "tickets/move", json!({"id": ticket["id"], "status": "done"})).await;
        board_notice(&mut listener, &area.primary).await;
        instant(&completed["completedAt"]);
        // Pin an older completion and archive time before repeating each
        // operation. Comparing calls made in the same millisecond hides a rewrite.
        sqlx::query(r#"UPDATE tickets SET "completedAt" = $2::text::timestamptz WHERE id = $1"#)
            .bind(id(&ticket)).bind(FIXED_UPDATED_AT).execute(&area.pool).await.unwrap();
        let repeated_done = owner_call(&area, "tickets/move",
            json!({"id": ticket["id"], "status": "done"})).await;
        board_notice(&mut listener, &area.primary).await;
        assert_eq!(repeated_done["completedAt"], FIXED_UPDATED_AT);
        let closed = owner_call(&area, "tickets/update", json!({"id": ticket["id"], "status": "closed", "assigneeBotId": next})).await;
        board_notice(&mut listener, &area.primary).await;
        assert_eq!(closed["completedAt"], FIXED_UPDATED_AT);
        assert_eq!(wakes(&area, &area.owner, &next).await, 0);
        let reopened = owner_call(&area, "tickets/move", json!({"id": ticket["id"], "status": "doing"})).await;
        board_notice(&mut listener, &area.primary).await;
        assert!(reopened["completedAt"].is_null());
        assert_eq!(wakes(&area, &area.owner, &next).await, 0);

        let archived = owner_call(&area, "tickets/update", json!({"id": ticket["id"], "archived": true, "assigneeBotId": third})).await;
        board_notice(&mut listener, &area.primary).await;
        instant(&archived["archivedAt"]);
        sqlx::query(r#"UPDATE tickets SET "archivedAt" = $2::text::timestamptz WHERE id = $1"#)
            .bind(id(&ticket)).bind(FIXED_UPDATED_AT).execute(&area.pool).await.unwrap();
        let repeated = owner_call(&area, "tickets/update", json!({"id": ticket["id"], "archived": true})).await;
        board_notice(&mut listener, &area.primary).await;
        assert_eq!(repeated["archivedAt"], FIXED_UPDATED_AT);
        assert_eq!(wakes(&area, &area.owner, &third).await, 0);

        let restored_by_member = area.rpc(Some(&area.member), &area.primary, "tickets/update",
            json!({"id": ticket["id"], "archived": false})).await.ok();
        board_notice(&mut listener, &area.primary).await;
        assert!(restored_by_member["archivedAt"].is_null());
        assert_eq!(wakes(&area, &area.owner, &third).await, 0);

        owner_call(&area, "tickets/update", json!({"id": ticket["id"], "archived": true})).await;
        board_notice(&mut listener, &area.primary).await;
        let restored = owner_call(&area, "tickets/update", json!({"id": ticket["id"], "archived": false})).await;
        board_notice(&mut listener, &area.primary).await;
        assert!(restored["archivedAt"].is_null());
        assert_eq!(wakes(&area, &area.owner, &third).await, 1);

        let reassigned = owner_call(&area, "tickets/update", json!({"id": ticket["id"], "assigneeBotId": next})).await;
        board_notice(&mut listener, &area.primary).await;
        assert_eq!(reassigned["assigneeBotId"], next);
        assert_eq!(wakes(&area, &area.owner, &next).await, 1);
        assert_eq!(count(&area.pool, "SELECT count(*) FROM messages").await, 0);
    }).await;
}

async fn with_tickets(deployment_board: bool, exercise: impl AsyncFnOnce(Area)) {
    with_area(deployment_board, async |area| {
        let pool = area.pool.clone();
        // The worker queue is shared infrastructure. Serialize fixture DDL.
        let mut tx = pool.begin().await.expect("begin queue setup");
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('rakazo ticket acceptance queue'))")
            .execute(&mut *tx)
            .await
            .expect("lock queue setup");
        sqlx::raw_sql(rakazo_db::CREATE_JOBS_TABLE_SQL)
            .execute(&mut *tx)
            .await
            .expect("install worker queue");
        tx.commit().await.expect("commit queue setup");

        let result = AssertUnwindSafe(exercise(area)).catch_unwind().await;
        // IDs come from the isolated schema even when an assertion panics.
        sqlx::query(
            r#"DELETE FROM public.rakazo_jobs j USING runs r
                       WHERE j.task = 'run.continue' AND j.payload->>'runId' = r.id"#,
        )
        .execute(&pool)
        .await
        .expect("remove ticket fixture jobs");
        let has_mirror: bool =
            sqlx::query_scalar("SELECT to_regclass('public.rakazo_runs') IS NOT NULL")
                .fetch_one(&pool)
                .await
                .expect("check worker run table");
        if has_mirror {
            sqlx::query("DELETE FROM public.rakazo_runs w USING runs r WHERE w.run_id = r.id")
                .execute(&pool)
                .await
                .expect("remove ticket fixture worker runs");
        }
        if let Err(panic) = result {
            resume_unwind(panic);
        }
    })
    .await;
}

async fn enable_board(area: &Area, session: &Session) {
    sqlx::query(r#"UPDATE "user" SET labs = $2 WHERE id = $1"#)
        .bind(&session.user_id)
        .bind(&["board"][..])
        .execute(&area.pool)
        .await
        .expect("set board lab");
}

async fn owner_reply(area: &Area, procedure: &str, input: Value) -> Reply {
    area.rpc(Some(&area.owner), &area.primary, procedure, input)
        .await
}

async fn owner_call(area: &Area, procedure: &str, input: Value) -> Value {
    owner_reply(area, procedure, input).await.ok()
}

async fn make_ticket(area: &Area, bot: &str, title: &str, description: Option<&str>) -> Value {
    let mut input = json!({"assigneeBotId": bot, "title": title});
    if let Some(description) = description {
        input["description"] = json!(description);
    }
    owner_call(area, "tickets/create", input).await
}

fn all_routes(bot: &str, ticket: &str) -> [(&'static str, Value); 10] {
    [
        ("boards/list", Value::Null),
        ("boards/get", Value::Null),
        ("boards/rename", json!({"name": "Denied"})),
        ("tickets/list", json!({})),
        ("tickets/get", json!({"id": ticket})),
        (
            "tickets/create",
            json!({"assigneeBotId": bot, "title": "Denied"}),
        ),
        ("tickets/update", json!({"id": ticket, "title": "Denied"})),
        ("tickets/move", json!({"id": ticket, "status": "doing"})),
        (
            "tickets/comment",
            json!({"ticketId": ticket, "body": "Denied"}),
        ),
        ("tickets/comments", json!({"ticketId": ticket})),
    ]
}

async fn ticket_rows(pool: &PgPool) -> Value {
    sqlx::query_scalar(
        r#"SELECT jsonb_build_array(
            (SELECT jsonb_agg(to_jsonb(b) ORDER BY id) FROM boards b),
            (SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM tickets t),
            (SELECT jsonb_agg(to_jsonb(c) ORDER BY id) FROM ticket_comments c),
            (SELECT jsonb_agg(to_jsonb(r) ORDER BY id) FROM runs r),
            (SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM tasks t),
            (SELECT jsonb_agg(to_jsonb(j) ORDER BY j.id) FROM public.rakazo_jobs j
             JOIN runs r ON r.id = j.payload->>'runId' WHERE j.task = 'run.continue'))"#,
    )
    .fetch_one(pool)
    .await
    .expect("read ticket fixture snapshot")
}

async fn count(pool: &PgPool, statement: &'static str) -> i64 {
    sqlx::query_scalar(statement)
        .fetch_one(pool)
        .await
        .expect("read fixture count")
}

async fn set_updated_at(area: &Area, ticket: &Value, stamp: &str) {
    sqlx::query(r#"UPDATE tickets SET "updatedAt" = $2::text::timestamptz WHERE id = $1"#)
        .bind(id(ticket))
        .bind(stamp)
        .execute(&area.pool)
        .await
        .expect("pin ticket update time");
}

async fn ids_in_desc_order(area: &Area, ids: &[&str]) -> Vec<String> {
    // Match the test database's collation when timestamps tie.
    sqlx::query_scalar("SELECT id FROM tickets WHERE id = ANY($1) ORDER BY id DESC")
        .bind(ids)
        .fetch_all(&area.pool)
        .await
        .expect("order fixture ids")
}

fn id(row: &Value) -> &str {
    row["id"].as_str().expect("row id")
}

fn lower_ref(ticket: &Value) -> String {
    ticket["ref"]
        .as_str()
        .expect("ticket reference")
        .to_ascii_lowercase()
}

fn instant(value: &Value) -> chrono::DateTime<chrono::FixedOffset> {
    let iso = value.as_str().expect("ticket timestamp");
    let time = chrono::DateTime::parse_from_rfc3339(iso).expect("valid ISO time");
    assert_eq!(
        iso,
        time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    );
    time
}

async fn board_notice(listener: &mut PgListener, space_id: &str) {
    let topic = format!("space-changes:{space_id}");
    tokio::time::timeout(NOTICE_WAIT, async {
        loop {
            let notice = listener
                .recv()
                .await
                .expect("receive PostgreSQL board signal");
            let Ok(value) = serde_json::from_str::<Value>(notice.payload()) else {
                continue;
            };
            if value["topic"] == topic {
                assert!(
                    value["payload"] == "board",
                    "expected a board change signal"
                );
                break;
            }
        }
    })
    .await
    .expect("board change signalled");
}

async fn assert_no_board_signal(area: &Area, listener: &mut PgListener) {
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(REFUSAL_FENCE)
        .bind(&area.primary)
        .execute(&area.pool)
        .await
        .expect("send notification fence");
    let topics = [
        format!("space-changes:{}", area.primary),
        format!("space-changes:{}", area.other),
    ];
    tokio::time::timeout(NOTICE_WAIT, async {
        loop {
            let notice = listener.recv().await.expect("receive notification fence");
            if notice.channel() == REFUSAL_FENCE && notice.payload() == area.primary {
                break;
            }
            if notice.channel() == "rakazo_events"
                && let Ok(value) = serde_json::from_str::<Value>(notice.payload())
            {
                assert!(
                    !topics.iter().any(|topic| value["topic"] == *topic),
                    "a scoped or refused ticket call published an event"
                );
            }
        }
    })
    .await
    .expect("receive notification fence");
}

async fn wakes(area: &Area, owner: &Session, bot_id: &str) -> usize {
    let runs: Vec<(String, bool)> = sqlx::query_as(
        r#"SELECT r.id, COALESCE(r.status = 'queued' AND r."userId" = $2
                    AND t.status = 'queued' AND t."spaceId" = r."spaceId"
                    AND t."userId" = r."userId" AND t."botId" = r."botId"
                    AND t."threadId" = r."threadId" AND thr."botId" = r."botId"
                    AND EXISTS (SELECT 1 FROM public.rakazo_jobs j
                                WHERE j.task = 'run.continue' AND j.payload->>'runId' = r.id),
                    false)
           FROM runs r LEFT JOIN tasks t ON t.id = r."taskId"
           LEFT JOIN threads thr ON thr.id = r."threadId"
           WHERE r."spaceId" = $1 AND r."botId" = $3 AND r.trigger = 'tickets'"#,
    )
    .bind(&area.primary)
    .bind(&owner.user_id)
    .bind(bot_id)
    .fetch_all(&area.pool)
    .await
    .expect("read ticket wakes");
    assert!(
        runs.iter().all(|(_, queued)| *queued),
        "ticket wakes should queue their owning bot and task"
    );
    runs.len()
}
