use super::*;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn failed_queue_wake_preserves_the_saved_ticket_and_run() {
    with_tickets(true, async |mut area| {
        let bot = area.bot(&area.primary, &area.owner, "shared", false).await;
        reject_fixture_queue_wakes(&area.pool).await;

        let ticket = make_ticket(&area, &bot, "Ticket saved before wake", None).await;
        assert_eq!(ticket["assigneeBotId"], bot);
        let (queued_run, queued_job): (bool, bool) = sqlx::query_as(
            r#"SELECT r.status = 'queued' AND t.status = 'queued',
                      EXISTS (SELECT 1 FROM public.rakazo_jobs j
                              WHERE j.task = 'run.continue' AND j.payload->>'runId' = r.id)
               FROM runs r JOIN tasks t ON t.id = r."taskId"
               WHERE r.trigger = 'tickets' AND r."spaceId" = $1 AND r."botId" = $2"#,
        )
        .bind(&area.primary)
        .bind(&bot)
        .fetch_one(&area.pool)
        .await
        .expect("read durable wake state");
        assert!(queued_run, "the committed run is available for recovery");
        assert!(!queued_job, "the queue rejected the wake");
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT is_called FROM ticket_queue_attempts")
                .fetch_one(&area.pool)
                .await
                .expect("read queue attempt marker"),
            "the wake tried to enqueue"
        );

        let persisted: String = sqlx::query_scalar("SELECT id FROM tickets WHERE id = $1")
            .bind(id(&ticket))
            .fetch_one(&area.pool)
            .await
            .expect("read saved ticket");
        assert_eq!(persisted, id(&ticket));
        area.restart();
        assert_eq!(
            owner_call(&area, "tickets/get", json!({"id": ticket["id"]})).await,
            ticket
        );
    })
    .await;
}

async fn reject_fixture_queue_wakes(pool: &PgPool) {
    let mut tx = pool.begin().await.expect("begin queue failure fixture");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('rakazo ticket acceptance queue'))")
        .execute(&mut *tx)
        .await
        .expect("lock shared queue fixture");
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&mut *tx)
        .await
        .expect("isolated test schema");
    assert!(schema.strip_prefix("api_test_").is_some_and(|nonce| {
        nonce.len() == 16 && nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
    }));
    // Scope the public trigger to this schema's runs. Dropping the fixture
    // schema drops the trigger with its function, including on test panic.
    let ddl = format!(
        r#"CREATE SEQUENCE "{schema}".ticket_queue_attempts;
           CREATE FUNCTION "{schema}".reject_ticket_queue() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
               IF EXISTS (SELECT 1 FROM "{schema}".runs WHERE id = NEW.payload->>'runId') THEN
                   PERFORM nextval('"{schema}".ticket_queue_attempts');
                   RAISE EXCEPTION 'ticket acceptance queue failure';
               END IF;
               RETURN NEW;
           END;
           $$;
           CREATE TRIGGER "{schema}_ticket_queue" BEFORE INSERT ON public.rakazo_jobs
               FOR EACH ROW WHEN (NEW.task = 'run.continue')
               EXECUTE FUNCTION "{schema}".reject_ticket_queue();"#
    );
    sqlx::raw_sql(&ddl)
        .execute(&mut *tx)
        .await
        .expect("install isolated queue failure");
    tx.commit().await.expect("commit queue failure fixture");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn private_assignee_wakes_in_its_bot_thread() {
    with_tickets(true, async |area| {
        let bot = area.bot(&area.primary, &area.owner, "private", false).await;
        let bot_thread: String =
            sqlx::query_scalar(r#"SELECT id FROM threads WHERE "spaceId" = $1 AND "botId" = $2"#)
                .bind(&area.primary)
                .bind(&bot)
                .fetch_one(&area.pool)
                .await
                .expect("read the bot's main thread");
        let member_thread = support::fixture_id("thread");
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "userId", "memberBotId", "memberUserId")
               VALUES ($1, $2, $3, $4, $3)"#,
        )
        .bind(&member_thread)
        .bind(&area.primary)
        .bind(&area.owner.user_id)
        .bind(&bot)
        .execute(&area.pool)
        .await
        .expect("seed the owner's separate private thread");

        make_ticket(&area, &bot, "Assign to a private bot", None).await;
        assert_eq!(wakes(&area, &area.owner, &bot).await, 1);
        let (run_thread, task_thread): (String, String) = sqlx::query_as(
            r#"SELECT r."threadId", t."threadId" FROM runs r JOIN tasks t ON t.id = r."taskId"
               WHERE r."spaceId" = $1 AND r."botId" = $2 AND r.trigger = 'tickets'"#,
        )
        .bind(&area.primary)
        .bind(&bot)
        .fetch_one(&area.pool)
        .await
        .expect("read private bot's ticket wake");
        assert_eq!(run_thread, bot_thread);
        assert_eq!(task_thread, bot_thread);
        assert_eq!(count(&area.pool, "SELECT count(*) FROM messages").await, 0);
    })
    .await;
}
