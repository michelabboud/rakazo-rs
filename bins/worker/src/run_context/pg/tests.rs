//! The PostgreSQL lane runs these against a migrated TEST_DATABASE_URL.

use std::future::Future;
use std::panic::{AssertUnwindSafe, resume_unwind};

use futures_util::FutureExt;
use std::sync::Arc;

use chrono::TimeDelta;
use rakazo_adapters::AbortSignal;
use rakazo_auth::content_rows::{
    ContentKeyRing, seal_message_blocks, seal_mirror_prompt, seal_reply_quotes,
};
use rakazo_contracts::ids::RunStatus;
use rakazo_db::content_read::ContentReadError;
use rakazo_db::{Job, PgJobQueue};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;

use super::*;
use crate::dispatch::{HandlerOutcome, JobContext, RUN_CONTINUE_TASK, run_continue_handler};
use crate::queue::WorkerQueue;
use crate::run_context::{prepare, tests::model_server};
use crate::run_store::RunStore;
use crate::runtime::WorkerRuntime;
use crate::telemetry::NoopSpanExporter;

const BASE_TIME: i64 = 1_767_225_600;

fn baseline(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(BASE_TIME, 0).unwrap() + TimeDelta::seconds(seconds)
}

struct Fixture {
    pool: PgPool,
    prefix: String,
    space: String,
    bot: String,
    thread: String,
    owner: String,
    member: String,
}

impl Fixture {
    async fn new() -> Self {
        let url = std::env::var("TEST_DATABASE_URL").expect("requires TEST_DATABASE_URL");
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .expect("connect TEST_DATABASE_URL");
        rakazo_db::migrate::migrate_all(&pool).await.unwrap();
        PgJobQueue::new(pool.clone()).migrate().await.unwrap();
        crate::run_store::ensure_run_schema(&pool).await.unwrap();

        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let prefix = format!("w_context_{:016x}", u64::from_ne_bytes(random));
        let space = format!("{prefix}_space");
        let bot = format!("{prefix}_bot");
        let thread = format!("{prefix}_thread");
        let owner = format!("{prefix}_owner");
        let member = format!("{prefix}_member");
        sqlx::query(r#"INSERT INTO spaces (id,"organizationId",name) VALUES ($1,$1,'Context')"#)
            .bind(&space)
            .execute(&pool)
            .await
            .unwrap();
        for (user, name) in [(&owner, "Riley"), (&member, "Alex")] {
            sqlx::query(r#"INSERT INTO "user" (id,name,email,timezone) VALUES ($1,$2,$3,'Pacific/Auckland')"#)
                .bind(user).bind(name).bind(format!("{user}@example.invalid")).execute(&pool).await.unwrap();
            sqlx::query(
                r#"INSERT INTO space_members (id,"spaceId","organizationId","userId","createdAt")
                           VALUES ($1,$2,$2,$1,$3)"#,
            )
            .bind(user)
            .bind(&space)
            .bind(baseline(0))
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(r#"INSERT INTO bots (id,"spaceId","userId",name,description,instructions,color,"updatedAt","modelProvider","modelId")
                       VALUES ($1,$2,$3,'Ada','Prepares summaries.','Use clear language.','blue',$4,'local','test')"#)
            .bind(&bot).bind(&space).bind(&owner).bind(baseline(0)).execute(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO threads (id,"spaceId","botId","userId") VALUES ($1,$2,$3,$4)"#)
            .bind(&thread)
            .bind(&space)
            .bind(&bot)
            .bind(&owner)
            .execute(&pool)
            .await
            .unwrap();

        Self {
            pool,
            prefix,
            space,
            bot,
            thread,
            owner,
            member,
        }
    }

    fn id(&self, suffix: &str) -> String {
        format!("{}_{suffix}", self.prefix)
    }

    async fn run(
        &self,
        suffix: &str,
        thread: &str,
        user: &str,
        trigger: &str,
        seconds: i64,
        prompt: &str,
    ) -> RunRecord {
        let run = RunRecord::new(self.id(suffix), &self.bot, thread, prompt);
        sqlx::query(
            r#"INSERT INTO public.rakazo_runs
               (run_id,bot_id,thread_id,prompt,status,status_history,space_id,user_id,trigger,created_at,updated_at)
               VALUES ($1,$2,$3,$4,'queued','["queued"]',$5,$6,$7,$8,$8)"#,
        )
        .bind(&run.run_id).bind(&self.bot).bind(thread).bind(prompt)
        .bind(&self.space).bind(user).bind(trigger).bind(baseline(seconds))
        .execute(&self.pool).await.unwrap();
        run
    }

    async fn message(&self, row: SeedMessage<'_>) -> String {
        let id = self.id(&format!(
            "{}-{}",
            row.thread.trim_start_matches(&self.prefix),
            row.seq
        ));
        sqlx::query(
            r#"INSERT INTO messages (id,"threadId",seq,role,blocks,"botId","authorUserId","runId","clientNonce","searchTokens","createdAt")
               VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'{}',$10)"#,
        )
        .bind(&id).bind(row.thread).bind(row.seq).bind(row.role).bind(row.blocks)
        .bind(&self.bot).bind(row.author).bind(row.run).bind(row.nonce).bind(baseline(i64::from(row.seq)))
        .execute(&self.pool).await.unwrap();
        id
    }

    async fn user_text(
        &self,
        thread: &str,
        seq: i32,
        author: &str,
        run: Option<&str>,
        text: &str,
    ) -> String {
        self.message(SeedMessage {
            thread,
            seq,
            role: "user",
            author: Some(author),
            run,
            blocks: json!([{"kind":"text","text":text}]),
            nonce: None,
        })
        .await
    }

    async fn request(
        &self,
        run: &RunRecord,
        ring: Option<&ContentKeyRing>,
    ) -> Result<rakazo_adapters::AgentRunRequest, ContextError> {
        prepare(&RunStore::pg(self.pool.clone()), run, ring)
            .await
            .map(|prepared| prepared.request)
    }

    async fn cleanup(&self) {
        // The prefix is generated per case. starts_with treats its underscores literally.
        for sql in [
            r#"DELETE FROM public.rakazo_jobs WHERE starts_with(payload->>'runId', $1)"#,
            r#"DELETE FROM steering_messages WHERE starts_with(id, $1)"#,
            r#"DELETE FROM events WHERE starts_with("threadId", $1)"#,
            r#"DELETE FROM thread_reads WHERE starts_with("threadId", $1)"#,
            r#"DELETE FROM messages WHERE starts_with("threadId", $1)"#,
            r#"DELETE FROM public.rakazo_runs WHERE starts_with(run_id, $1)"#,
            r#"DELETE FROM runs WHERE starts_with(id, $1)"#,
            r#"DELETE FROM tasks WHERE starts_with(id, $1)"#,
            r#"DELETE FROM routines WHERE starts_with(id, $1)"#,
            r#"DELETE FROM threads WHERE starts_with(id, $1)"#,
            r#"DELETE FROM external_conversations WHERE starts_with(id, $1)"#,
            r#"DELETE FROM space_keys WHERE starts_with("spaceId", $1)"#,
            r#"DELETE FROM bots WHERE starts_with(id, $1)"#,
            r#"DELETE FROM space_members WHERE starts_with("spaceId", $1)"#,
            r#"DELETE FROM spaces WHERE starts_with(id, $1)"#,
            r#"DELETE FROM "user" WHERE starts_with(id, $1)"#,
        ] {
            sqlx::query(sql)
                .bind(&self.prefix)
                .execute(&self.pool)
                .await
                .unwrap();
        }
        self.pool.close().await;
    }
}

struct SeedMessage<'a> {
    thread: &'a str,
    seq: i32,
    role: &'a str,
    author: Option<&'a str>,
    run: Option<&'a str>,
    blocks: Value,
    nonce: Option<&'a str>,
}

async fn with_fixture<F, Work>(work: F)
where
    F: FnOnce(Arc<Fixture>) -> Work,
    Work: Future<Output = ()>,
{
    let fixture = Arc::new(Fixture::new().await);
    let result = AssertUnwindSafe(work(Arc::clone(&fixture)))
        .catch_unwind()
        .await;
    fixture.cleanup().await;
    if let Err(payload) = result {
        resume_unwind(payload);
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_has_a_bounded_window_and_uses_only_contiguous_compaction() {
    with_fixture(|db| async move {
        let run = db.run("current", &db.thread, &db.owner, "user", 3_000, "Current request").await;
        sqlx::query(
            r#"INSERT INTO messages (id,"threadId",seq,role,blocks,"botId","authorUserId","searchTokens","createdAt")
            SELECT $1 || '-window-' || seq, $2, seq, 'user',
                   jsonb_build_array(jsonb_build_object('kind','text','text','Earlier ' || seq)),
                   $3,$4,'{}',$5 FROM generate_series(0, 204) seq"#,
        ).bind(&db.prefix).bind(&db.thread).bind(&db.bot).bind(&db.owner).bind(baseline(0))
            .execute(&db.pool).await.unwrap();
        db.user_text(&db.thread, 205, &db.owner, Some(&run.run_id), "Current request").await;
        let pending = db.user_text(&db.thread, 204 + 2, &db.owner, None, "Next turn").await;
        sqlx::query(r#"INSERT INTO steering_messages (id,"messageId","botId","userId") VALUES ($1,$2,$3,$4)"#)
            .bind(db.id("pending")).bind(pending).bind(&db.bot).bind(&db.owner).execute(&db.pool).await.unwrap();
        let request = db.request(&run, None).await.unwrap();
        assert_eq!(request.history.len(), 199);
        assert_eq!(request.history.first().unwrap().content, "Earlier 6");
        assert_eq!(request.history.last().unwrap().content, "Earlier 204");
        assert_eq!(request.prompt.matches("Current request").count(), 1);

        sqlx::query(r#"UPDATE threads SET "historyCompactionSummary"='Earlier decisions', "historyCompactedUpToSeq"=199 WHERE id=$1"#)
            .bind(&db.thread).execute(&db.pool).await.unwrap();
        let compacted = db.request(&run, None).await.unwrap();
        assert_eq!(compacted.history.len(), 6);
        assert!(compacted.history[0].content.contains("Earlier decisions"));
        assert_eq!(compacted.history[1].content, "Earlier 200");
        sqlx::query(r#"DELETE FROM messages WHERE "threadId"=$1 AND seq=201"#)
            .bind(&db.thread).execute(&db.pool).await.unwrap();
        let gap = db.request(&run, None).await.unwrap();
        assert!(!gap.history.iter().any(|row| row.content.contains("Earlier decisions")));
        assert_eq!(gap.history.first().unwrap().content, "Earlier 5");
        let attached = db.user_text(&db.thread, 207, &db.owner, None, "Use the short version").await;
        sqlx::query(r#"INSERT INTO steering_messages (id,"messageId","botId","userId","runId")
                       VALUES ($1,$2,$3,$4,$5)"#)
            .bind(db.id("attached")).bind(attached).bind(&db.bot).bind(&db.owner).bind(&run.run_id)
            .execute(&db.pool).await.unwrap();
        let resumed = db.request(&run, None).await.unwrap();
        assert!(resumed.prompt.contains("Additional user context:"));
        assert!(resumed.prompt.find("Current request").unwrap() < resumed.prompt.find("Use the short version").unwrap());
        assert!(!resumed.history.iter().any(|item| item.content.contains("Use the short version")));
        assert!(!resumed.prompt.contains("Next turn"));
        sqlx::query(r#"UPDATE threads SET "historyCompactedUpToSeq"=207, "historyCompactionSummary"='More recent summary' WHERE id=$1"#)
            .bind(&db.thread).execute(&db.pool).await.unwrap();
        let later_summary = db.request(&run, None).await.unwrap();
        assert!(!later_summary.history.iter().any(|item| item.content.contains("More recent summary")));
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_member_and_external_conversation_scope() {
    with_fixture(|db| async move {
        sqlx::query(r#"UPDATE bots SET "conversationMode"='private' WHERE id=$1"#)
            .bind(&db.bot).execute(&db.pool).await.unwrap();
        let private = db.id("private");
        let other = db.id("other");
        for (thread, user) in [(&private, &db.owner), (&other, &db.member)] {
            sqlx::query(r#"INSERT INTO threads (id,"spaceId","memberBotId","memberUserId","userId") VALUES ($1,$2,$3,$4,$4)"#)
                .bind(thread).bind(&db.space).bind(&db.bot).bind(user).execute(&db.pool).await.unwrap();
            db.user_text(thread, 0, user, None, if thread == &private { "Riley history" } else { "Alex history" }).await;
        }
        let owned = db.run("private_run", &private, &db.owner, "user", 20, "Continue").await;
        let cross = db.run("other_run", &other, &db.owner, "user", 20, "Continue").await;
        let shared = db.run("moved_chat", &db.thread, &db.owner, "user", 20, "Continue").await;
        let request = db.request(&owned, None).await.unwrap();
        assert_eq!(request.history.len(), 1);
        assert_eq!(request.history[0].content, "Riley history");
        assert!(matches!(db.request(&cross, None).await, Err(ContextError::Scope)));
        assert!(matches!(db.request(&shared, None).await, Err(ContextError::Scope)));

        let external = db.id("external");
        let chat = db.id("chat");
        sqlx::query(r#"INSERT INTO external_conversations (id,provider,"workspaceId","externalKey","conversationId","spaceId","botId","userId","updatedAt")
                       VALUES ($1,'test',$1,$1,$1,$2,$3,$4,$5)"#)
            .bind(&external).bind(&db.space).bind(&db.bot).bind(&db.owner).bind(baseline(0)).execute(&db.pool).await.unwrap();
        sqlx::query(r#"INSERT INTO threads (id,"spaceId","externalConversationId","userId") VALUES ($1,$2,$3,$4)"#)
            .bind(&chat).bind(&db.space).bind(&external).bind(&db.owner).execute(&db.pool).await.unwrap();
        let messaging = db.run("messaging", &chat, &db.owner, "messaging", 20, "Current external request").await;
        db.user_text(&chat, 0, &db.owner, None, "Different chat surface").await;
        for (seq, channel, text, run) in [
            (1, "first-channel", "Related message", None),
            (2, "other-channel", "Unrelated question", None),
            (3, "first-channel", "Current external request", Some(messaging.run_id.as_str())),
        ] {
            db.message(SeedMessage { thread: &chat, seq, role: "user", author: None, run,
                blocks: json!([{"kind":"channel_message","channelId":channel,"fromLabel":"Pat","text":text}]), nonce: None }).await;
        }
        let since = db.request(&messaging, None).await.unwrap();
        assert_eq!(since.history.len(), 1);
        assert_eq!(since.history[0].content, "[from Pat] Related message");
        assert!(since.instructions.contains("someone other than your owner"));
        let non_messaging = db.run("external_mismatch", &chat, &db.owner, "user", 20, "Continue").await;
        assert!(matches!(db.request(&non_messaging, None).await, Err(ContextError::Scope)));
    }).await;
}

fn ring() -> ContentKeyRing {
    ContentKeyRing::from_env(&|name| (name == "ENCRYPTION_KEY").then(|| "47".repeat(32))).unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sealed_history_and_current_prompt_open_with_a_fresh_keyring() {
    with_fixture(|db| async move {
        let writer = ring();
        let key = rakazo_db::space_keys::ensure_current_key(&db.pool, &writer, &db.space).await.unwrap().unwrap();
        let history_key_id = db.id("history_key");
        let history_version = key.version + 1;
        let (history_key, master, wrapped) = writer.mint_space_key(&history_key_id, &db.space, history_version);
        sqlx::query(r#"INSERT INTO space_keys (id,"spaceId","version","masterKeyId","wrappedKey") VALUES ($1,$2,$3,$4,$5)"#)
            .bind(&history_key_id).bind(&db.space).bind(history_version as i32).bind(master).bind(wrapped)
            .execute(&db.pool).await.unwrap();
        let previous = db.user_text(&db.thread, 0, &db.owner, None, "Earlier words").await;
        let run = db.run("sealed", &db.thread, &db.owner, "user", 1, "Current words").await;
        let current = db.user_text(&db.thread, 1, &db.owner, Some(&run.run_id), "Current words").await;
        let location = |table: &str, column: &str, id: &str| ContentLocation {
            table: table.into(), column: column.into(), row_id: id.into(), owner: db.thread.clone(),
        };
        let sealed = seal_message_blocks(&history_key, &location("messages", "blocks", &previous),
            &json!([{"kind":"text","text":"Earlier words"}]));
        let quotes = seal_reply_quotes(&key, &location("messages", "replyQuotes", &current),
            &json!([{"messageId":previous,"quote":"Earlier words","comment":"Please clarify"}]));
        let encrypted_prompt = seal_mirror_prompt(&key, &location("rakazo_runs", "prompt", &run.run_id), "Current words");
        sqlx::query("UPDATE public.rakazo_runs SET prompt=$2 WHERE run_id=$1")
            .bind(&run.run_id).bind(&encrypted_prompt).execute(&db.pool).await.unwrap();
        sqlx::query("UPDATE messages SET blocks=$2 WHERE id=$1")
            .bind(&previous).bind(sealed).execute(&db.pool).await.unwrap();
        sqlx::query(r#"UPDATE messages SET "replyToMessageId"=$2,"replyQuote"='Earlier words',"replyQuotes"=$3 WHERE id=$1"#)
            .bind(&current).bind(&previous).bind(quotes).execute(&db.pool).await.unwrap();
        let mut run = run;
        run.prompt = encrypted_prompt;
        let reader = ring();
        let request = db.request(&run, Some(&reader)).await.unwrap();
        assert_eq!(request.history[0].content, "Earlier words");
        assert!(request.prompt.contains("Please clarify"));
        assert_eq!(request.prompt.matches("Current words").count(), 1);
        assert!(matches!(db.request(&run, None).await, Err(ContextError::Content(ContentReadError::MissingKeyRing))));

        let unreadable = json!([{"kind":"text","$sealed":format!("rkz1:{}:invalid", history_key_id)}]);
        sqlx::query("UPDATE messages SET blocks=$2 WHERE id=$1")
            .bind(&previous).bind(unreadable).execute(&db.pool).await.unwrap();
        assert!(matches!(db.request(&run, Some(&reader)).await, Err(ContextError::Content(ContentReadError::Unreadable))));
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_second_turn_receives_predecessor_and_retry_has_the_same_history() {
    with_fixture(|db| async move {
        let first = db
            .run("first", &db.thread, &db.owner, "api", 1, "A question")
            .await;
        let second = db
            .run("second", &db.thread, &db.member, "user", 3, "A follow-up")
            .await;
        db.user_text(&db.thread, 1, &db.owner, Some(&first.run_id), "A question")
            .await;
        db.user_text(
            &db.thread,
            3,
            &db.member,
            Some(&second.run_id),
            "A follow-up",
        )
        .await;

        let (runtime, captured) = model_server(&["First result", "Second result"]).await;
        let queue = Arc::new(WorkerQueue::pg(PgJobQueue::new(db.pool.clone())));
        let store = Arc::new(RunStore::pg(db.pool.clone()));
        let handler = run_continue_handler(
            Arc::clone(&store),
            WorkerRuntime::Pi(runtime),
            Arc::new(NoopSpanExporter),
        );
        let dispatch = |run: &RunRecord| Job {
            name: RUN_CONTINUE_TASK.into(),
            payload: json!({"runId":run.run_id}),
            queue_name: Some(db.id("test_queue")),
            available_at: Some(baseline(0)),
            max_attempts: None,
            replace_key: Some(format!("run:{}", run.run_id)),
        };
        let ctx = JobContext {
            worker_id: db.id("worker"),
            stopping: AbortSignal::new(),
            drain: AbortSignal::new(),
            queue: Arc::clone(&queue),
        };
        let queue_name = db.id("test_queue");
        let pg_queue = PgJobQueue::new(db.pool.clone());
        queue.enqueue(&dispatch(&first)).await.unwrap();
        let claim = pg_queue
            .claim(&ctx.worker_id, Some(&queue_name))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            handler(ctx.clone(), claim.clone()).await.unwrap(),
            HandlerOutcome::Ack
        );
        assert!(queue.ack(&claim).await.unwrap());
        assert_eq!(
            store.status(&first.run_id).await.unwrap(),
            Some(RunStatus::Completed)
        );

        let initial = db.request(&second, None).await.unwrap();
        db.user_text(&db.thread, 100, &db.owner, None, "A later question")
            .await;
        db.message(SeedMessage {
            thread: &db.thread,
            seq: 101,
            role: "bot",
            author: None,
            run: Some(&second.run_id),
            blocks: json!([{"kind":"text","text":"Unfinished answer"}]),
            nonce: Some("partial-reply:prior-attempt"),
        })
        .await;
        store
            .transition(&second.run_id, RunStatus::Leased)
            .await
            .unwrap();
        store
            .transition(&second.run_id, RunStatus::Running)
            .await
            .unwrap();
        let reclaimed = db.request(&second, None).await.unwrap();
        assert_eq!(initial.history, reclaimed.history);
        queue.enqueue(&dispatch(&second)).await.unwrap();
        let claim = pg_queue
            .claim(&ctx.worker_id, Some(&queue_name))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            handler(ctx, claim.clone()).await.unwrap(),
            HandlerOutcome::Ack
        );
        assert!(queue.ack(&claim).await.unwrap());

        let posted = captured.await.unwrap();
        let messages = posted[1]["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert!(
            messages[0]["content"]
                .as_str()
                .unwrap()
                .contains("Use clear language.")
        );
        assert_eq!(
            messages[1],
            json!({"role":"user","content":"[Riley]: A question"})
        );
        assert_eq!(
            messages[2],
            json!({"role":"assistant","content":"First result"})
        );
        assert!(
            messages[3]["content"]
                .as_str()
                .unwrap()
                .starts_with("[Alex]: A follow-up")
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_routine_replay_reads_owner_turns_and_two_earlier_results() {
    with_fixture(|db| async move {
        let routine = db.id("daily");
        sqlx::query(
            r#"INSERT INTO routines (id,"spaceId","botId","userId","threadId",name,prompt,crons,"updatedAt")
               VALUES ($1,$2,$3,$4,$5,'Digest','Summarize the work','{}',$6)"#,
        ).bind(&routine).bind(&db.space).bind(&db.bot).bind(&db.owner).bind(&db.thread)
            .bind(baseline(0)).execute(&db.pool).await.unwrap();
        sqlx::query(r#"UPDATE threads SET "historyCompactedUpToSeq"=0, "historyCompactionSummary"='Folded text' WHERE id=$1"#)
            .bind(&db.thread).execute(&db.pool).await.unwrap();
        for (index, status) in ["completed", "completed", "completed", "queued"].into_iter().enumerate() {
            let id = db.id(&format!("routine_run{index}"));
            let task = db.id(&format!("task{index}"));
            let at = baseline(30 + index as i64 * 100);
            sqlx::query(
                r#"INSERT INTO tasks (id,"spaceId","botId","threadId","userId",prompt,status,"createdAt","updatedAt")
                   VALUES ($1,$2,$3,$4,$5,'Summarize',$6,$7,$7)"#,
            ).bind(&task).bind(&db.space).bind(&db.bot).bind(&db.thread).bind(&db.owner).bind(status)
                .bind(at).execute(&db.pool).await.unwrap();
            sqlx::query(
                r#"INSERT INTO runs (id,"spaceId","botId","threadId","userId","taskId","routineId",status,trigger,"createdAt","updatedAt")
                   VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'routine',$9,$9)"#,
            ).bind(&id).bind(&db.space).bind(&db.bot).bind(&db.thread).bind(&db.owner).bind(&task)
                .bind(&routine).bind(status).bind(at).execute(&db.pool).await.unwrap();
            if status == "completed" {
                db.message(SeedMessage { thread: &db.thread, seq: index as i32 + 2, role: "bot",
                    author: None, run: Some(&id), blocks: json!([{"kind":"text","text":format!("Digest {index}")}]),
                    nonce: None }).await;
            }
        }
        db.user_text(&db.thread, 0, &db.owner, None, "Compacted owner decision").await;
        db.user_text(&db.thread, 113, &db.member, None, "Another member's decision").await;
        for seq in 100..112 {
            db.user_text(&db.thread, seq, &db.owner, None, &format!("Decision {seq}")).await;
        }
        let run = db.run("routine_run3", &db.thread, &db.owner, "routine", 330, "Summarize").await;
        let request = db.request(&run, None).await.unwrap();
        assert!(request.recent_routine_history);
        assert!(request.prompt.contains("one scheduled run of your routine \"Digest\""));
        assert_eq!(request.history.len(), 12);
        assert_eq!(request.history[0].content, "Digest 1");
        assert_eq!(request.history[1].content, "Digest 2");
        assert_eq!(request.history[2].content, "Decision 102");
        assert_eq!(request.history[11].content, "Decision 111");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_unreadable_history_fails_dispatch_without_a_model_reply() {
    with_fixture(|db| async move {
        let run = db
            .run(
                "unreadable",
                &db.thread,
                &db.owner,
                "user",
                10,
                "Current question",
            )
            .await;
        db.message(SeedMessage {
            thread: &db.thread,
            seq: 0,
            role: "user",
            author: Some(&db.owner),
            run: None,
            blocks: json!([{"kind":"text","$sealed":"unreadable envelope"}]),
            nonce: None,
        })
        .await;
        db.user_text(
            &db.thread,
            1,
            &db.owner,
            Some(&run.run_id),
            "Current question",
        )
        .await;
        let pg_queue = PgJobQueue::new(db.pool.clone());
        let queue_name = db.id("unreadable_queue");
        pg_queue
            .enqueue(&Job {
                name: RUN_CONTINUE_TASK.into(),
                payload: json!({"runId":run.run_id}),
                queue_name: Some(queue_name.clone()),
                available_at: Some(baseline(0)),
                max_attempts: None,
                replace_key: Some(format!("run:{}", run.run_id)),
            })
            .await
            .unwrap();
        let claim = pg_queue
            .claim("worker", Some(&queue_name))
            .await
            .unwrap()
            .unwrap();
        let queue = Arc::new(WorkerQueue::pg(pg_queue));
        let store = Arc::new(RunStore::pg(db.pool.clone()));
        let handler = run_continue_handler(
            Arc::clone(&store),
            WorkerRuntime::scripted(),
            Arc::new(NoopSpanExporter),
        );
        let ctx = JobContext {
            worker_id: "worker".into(),
            stopping: AbortSignal::new(),
            drain: AbortSignal::new(),
            queue,
        };
        assert_eq!(handler(ctx, claim).await.unwrap(), HandlerOutcome::Ack);
        assert_eq!(
            store.status(&run.run_id).await.unwrap(),
            Some(RunStatus::Failed)
        );
        let events = store.events(&run.run_id).await.unwrap().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "error");
        assert_eq!(
            events[0].payload["message"],
            "stored content could not be opened"
        );
        let bot_rows: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messages WHERE "threadId"=$1 AND role='bot'"#,
        )
        .bind(&db.thread)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(bot_rows, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_legacy_run_without_a_thread_can_finish() {
    with_fixture(|db| async move {
        let run = db
            .run(
                "legacy",
                &db.id("missing_thread"),
                &db.owner,
                "user",
                10,
                "Continue the task",
            )
            .await;
        let pg_queue = PgJobQueue::new(db.pool.clone());
        let queue_name = db.id("legacy_queue");
        pg_queue
            .enqueue(&Job {
                name: RUN_CONTINUE_TASK.into(),
                payload: json!({"runId":run.run_id}),
                queue_name: Some(queue_name.clone()),
                available_at: Some(baseline(0)),
                max_attempts: None,
                replace_key: Some(format!("run:{}", run.run_id)),
            })
            .await
            .unwrap();
        let claim = pg_queue
            .claim("worker", Some(&queue_name))
            .await
            .unwrap()
            .unwrap();
        let queue = Arc::new(WorkerQueue::pg(pg_queue));
        let store = Arc::new(RunStore::pg(db.pool.clone()));
        let handler = run_continue_handler(
            Arc::clone(&store),
            WorkerRuntime::scripted(),
            Arc::new(NoopSpanExporter),
        );
        let ctx = JobContext {
            worker_id: "worker".into(),
            stopping: AbortSignal::new(),
            drain: AbortSignal::new(),
            queue,
        };
        assert_eq!(handler(ctx, claim).await.unwrap(), HandlerOutcome::Ack);
        assert_eq!(
            store.status(&run.run_id).await.unwrap(),
            Some(RunStatus::Completed)
        );
        let events = store.events(&run.run_id).await.unwrap().unwrap();
        assert!(events.iter().any(|event| event.kind == "done"));
    })
    .await;
}
