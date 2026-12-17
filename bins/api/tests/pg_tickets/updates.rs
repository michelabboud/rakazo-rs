use super::*;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn concurrent_ticket_updates_observe_the_preceding_write() {
    with_tickets(true, async |area| {
        let bot = area.bot(&area.primary, &area.owner, "shared", false).await;
        let ticket = make_ticket(&area, &bot, "Before updates", None).await;
        let ticket_id = id(&ticket);
        sqlx::query(
            r#"UPDATE tickets SET "archivedAt" = $2::text::timestamptz, "assigneeBotId" = NULL
               WHERE id = $1"#,
        )
        .bind(ticket_id)
        .bind(FIXED_UPDATED_AT)
        .execute(&area.pool)
        .await
        .expect("seed an archived ticket without an assignee");

        // The second update must see the first one's restore before choosing its archive time.
        let mut lock = area.pool.begin().await.expect("begin ticket lock");
        sqlx::query("SELECT id FROM tickets WHERE id = $1 FOR UPDATE")
            .bind(ticket_id)
            .fetch_one(&mut *lock)
            .await
            .expect("hold the ticket row");
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *lock)
            .await
            .expect("read lock holder");
        let restore = owner_reply(
            &area,
            "tickets/update",
            json!({"id": ticket_id, "archived": false, "title": "Restored"}),
        );
        tokio::pin!(restore);
        tokio::select! {
            reply = &mut restore => panic!("restore did not wait for the ticket ({})", reply.status),
            () = wait_for_blocked_requests(&area.pool, holder, 1) => {}
        }
        let archive = owner_reply(
            &area,
            "tickets/update",
            json!({"id": ticket_id, "archived": true, "description": "New description"}),
        );
        tokio::pin!(archive);
        tokio::select! {
            reply = &mut archive => panic!("archive did not wait for the ticket ({})", reply.status),
            () = wait_for_blocked_requests(&area.pool, holder, 2) => {}
        }
        lock.commit().await.expect("release ticket row");
        let (restored, archived) = tokio::join!(restore, archive);
        assert!(restored.ok()["archivedAt"].is_null());
        let archived = archived.ok();
        let archived_at = instant(&archived["archivedAt"]);
        assert!(archived_at > instant(&json!(FIXED_UPDATED_AT)));
        assert_eq!(archived["title"], "Restored");
        assert_eq!(archived["description"], "New description");

        let (title, description, stored_stamp): (String, Option<String>, chrono::DateTime<chrono::Utc>) =
            sqlx::query_as(r#"SELECT title, description, "archivedAt" FROM tickets WHERE id = $1"#)
                .bind(ticket_id)
                .fetch_one(&area.pool)
                .await
                .expect("read saved concurrent updates");
        assert_eq!(title, "Restored");
        assert_eq!(description.as_deref(), Some("New description"));
        assert_eq!(stored_stamp.timestamp_millis(), archived_at.timestamp_millis());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unrecognized_stored_values_render_defaults_without_waking_a_new_assignee() {
    with_tickets(true, async |area| {
        let bot = area.bot(&area.primary, &area.owner, "shared", false).await;
        let assignee = area.bot(&area.primary, &area.owner, "shared", false).await;
        let ticket = make_ticket(&area, &bot, "Imported ticket", None).await;
        let ticket_id = id(&ticket);
        sqlx::query("UPDATE tickets SET status = 'legacy status', priority = 'legacy priority' WHERE id = $1")
            .bind(ticket_id)
            .execute(&area.pool)
            .await
            .expect("seed legacy ticket values");

        let shown = owner_call(&area, "tickets/get", json!({"id": ticket_id})).await;
        assert_eq!(shown["status"], "todo");
        assert_eq!(shown["priority"], "normal");
        assert_eq!(
            owner_call(&area, "tickets/list", json!({"scope": "open"})).await["tickets"],
            json!([shown])
        );

        let updated = owner_call(
            &area,
            "tickets/update",
            json!({"id": ticket_id, "assigneeBotId": assignee}),
        )
        .await;
        assert_eq!(updated["assigneeBotId"], assignee);
        assert_eq!(updated["status"], "todo");
        assert_eq!(updated["priority"], "normal");
        assert_eq!(wakes(&area, &area.owner, &bot).await, 1);
        assert_eq!(wakes(&area, &area.owner, &assignee).await, 0);
        let stored: (String, String) =
            sqlx::query_as("SELECT status, priority FROM tickets WHERE id = $1")
                .bind(ticket_id)
                .fetch_one(&area.pool)
                .await
                .expect("read original status and priority");
        assert_eq!(stored, ("legacy status".into(), "legacy priority".into()));
    })
    .await;
}
