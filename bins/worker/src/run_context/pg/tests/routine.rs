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
        assert_eq!(outcome.skipped_no_thread, 1);
        assert!(outcome.fires.is_empty());
        let next: Option<DateTime<Utc>> = sqlx::query_scalar(r#"SELECT "nextRunAt" FROM routines WHERE id=$1"#)
            .bind(&hidden).fetch_one(&db.pool).await.unwrap();
        assert_eq!(next, Some(due));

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
