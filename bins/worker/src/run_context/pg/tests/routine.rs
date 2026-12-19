use super::*;
use rakazo_db::routines::RoutineRepository;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_private_routine_uses_its_creators_chat_and_waits_if_it_becomes_hidden() {
    with_fixture(|db| async move {
        let routine = db.id("private_routine");
        // Keep this occurrence older than the other scheduler fixtures.
        let due = DateTime::UNIX_EPOCH;
        sqlx::query(r#"UPDATE bots SET "conversationMode"='private' WHERE id=$1"#)
            .bind(&db.bot).execute(&db.pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO routines (id,"spaceId","botId","userId","threadId",name,prompt,
                                     crons,active,"nextRunAt","updatedAt")
               VALUES ($1,$2,$3,$4,$5,'Daily check','Check status',ARRAY['@once'],true,$6,$6)"#,
        )
        .bind(&routine).bind(&db.space).bind(&db.bot).bind(&db.member).bind(&db.thread)
        .bind(due).execute(&db.pool).await.unwrap();

        let repo = RoutineRepository::new(db.pool.clone());
        let outcome = repo.claim_due(due.timestamp_millis(), 1).await.unwrap();
        let fired = outcome.fires.iter().find(|fire| fire.routine_id == routine).unwrap();
        let store = RunStore::pg(db.pool.clone());
        let run = store.get(&fired.run_id).await.unwrap().unwrap();
        assert_ne!(run.thread_id, db.thread);
        let (member_bot, member_user): (String, String) = sqlx::query_as(
            r#"SELECT "memberBotId","memberUserId" FROM threads WHERE id=$1"#,
        )
        .bind(&run.thread_id).fetch_one(&db.pool).await.unwrap();
        assert_eq!((member_bot, member_user), (db.bot.clone(), db.member.clone()));
        assert!(db.request(&run, None).await.unwrap().prompt.contains("Daily check"));

        sqlx::query(r#"UPDATE bots SET "conversationMode"='shared' WHERE id=$1"#)
            .bind(&db.bot).execute(&db.pool).await.unwrap();
        let hidden = db.id("hidden_routine");
        sqlx::query(
            r#"INSERT INTO routines (id,"spaceId","botId","userId","memberUserId","threadId",name,
                                     prompt,crons,active,"nextRunAt","updatedAt")
               VALUES ($1,$2,$3,$4,$4,$5,'Private check','Check status',ARRAY['@once'],true,$6,$6)"#,
        )
        .bind(&hidden).bind(&db.space).bind(&db.bot).bind(&db.member).bind(&run.thread_id)
        .bind(due).execute(&db.pool).await.unwrap();
        let outcome = repo.claim_due(due.timestamp_millis(), 1).await.unwrap();
        // MEM-19 W4: a routine with no home chat skips the
        // occurrence; a one-shot has no successor, so it rests.
        assert_eq!(outcome.skipped.len(), 1);
        assert!(outcome.fires.is_empty());
        let (next, active): (Option<chrono::NaiveDateTime>, bool) = sqlx::query_as(r#"SELECT "nextRunAt", active FROM routines WHERE id=$1"#)
            .bind(&hidden).fetch_one(&db.pool).await.unwrap();
        assert_eq!(next, None);
        assert!(!active);

        // A waiting occurrence leaves the batch to routines that can run.
        let later = due + chrono::Duration::hours(1);
        let ready = db.id("ready_routine");
        sqlx::query(
            r#"INSERT INTO routines (id,"spaceId","botId","userId","threadId",name,prompt,
                                     crons,active,"nextRunAt","updatedAt")
               VALUES ($1,$2,$3,$4,$5,'Shared check','Check status',ARRAY['@once'],true,$6,$6)"#,
        )
        .bind(&ready).bind(&db.space).bind(&db.bot).bind(&db.member).bind(&db.thread)
        .bind(later).execute(&db.pool).await.unwrap();
        let outcome = repo.claim_due(later.timestamp_millis(), 1).await.unwrap();
        assert_eq!(outcome.fires.iter().map(|fire| &fire.routine_id).collect::<Vec<_>>(), [&ready]);
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_cancelled_routine_rejects_writes_from_the_previous_fence() {
    use crate::run_store::PgRunStore;

    with_fixture(|db| async move {
        let run = db
            .run("stopped", &db.thread, &db.owner, "routine", 0, "Test")
            .await;
        db.canonical_run(&run, &db.owner, "routine", None).await;
        let store = PgRunStore::new(db.pool.clone());
        store
            .transition(&run.run_id, RunStatus::Leased)
            .await
            .unwrap();
        store
            .transition(&run.run_id, RunStatus::Running)
            .await
            .unwrap();
        let fence = store.get(&run.run_id).await.unwrap().unwrap().fence;
        assert!(store.touch_fenced(&run.run_id, fence).await.unwrap());
        let mut tx = db.pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM threads WHERE id = $1 FOR UPDATE")
            .bind(&db.thread)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert!(
            rakazo_db::run_cancellation::cancel_locked_thread_run(
                &mut tx,
                &run.run_id,
                &db.thread,
                &db.space,
                &db.bot,
            )
            .await
            .unwrap()
        );
        tx.commit().await.unwrap();

        let stopped = store.get(&run.run_id).await.unwrap().unwrap();
        assert_eq!(stopped.status, RunStatus::Cancelled);
        assert_eq!(stopped.fence, fence + 1);
        assert_eq!(
            stopped.status_history,
            [
                RunStatus::Queued,
                RunStatus::Leased,
                RunStatus::Running,
                RunStatus::Cancelled,
            ]
        );
        assert!(!store.touch_fenced(&run.run_id, fence).await.unwrap());
        assert!(
            !store
                .transition_fenced(&run.run_id, RunStatus::Completed, fence)
                .await
                .unwrap()
        );
        assert!(
            !store
                .record_error_fenced(&run.run_id, "Test", fence)
                .await
                .unwrap()
        );
    })
    .await;
}
