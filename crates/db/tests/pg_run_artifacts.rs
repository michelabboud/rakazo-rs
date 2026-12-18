//! PAG-19 acceptance: run-made files through the shared store —
//! worker/API layout (F1), version families under contention
//! (F6), private/group/helper scoping (F3, F5), `also` rollback
//! and retry (F7), refusal texts (F3, F4), and the space signal
//! after commit (F8). Gated like the other db PG suites.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use sqlx::postgres::{PgConnectOptions, PgListener, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgPool, Row};

use rakazo_db::artifact_files::ArtifactFiles;
use rakazo_db::run_artifacts::{AttachError, FileDeps, RunFile, attach_run_file};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool, PathBuf) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'run_artifacts_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new().max_connections(8).connect_lazy_with(
        options.database(&dbname).options([("TimeZone", "UTC")]),
    );
    let root = std::env::temp_dir().join(format!(
        "rakazo-pag19-{}-{}",
        std::process::id(),
        dbname.strip_prefix("run_artifacts_").unwrap_or("x")
    ));
    let check = tokio::spawn({
        let pool = pool.clone();
        let root = root.clone();
        async move {
            rakazo_db::migrate_all(&pool).await.unwrap();
            exercise(pool, root).await;
        }
    })
    .await;
    pool.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let _ = tokio::fs::remove_dir_all(&root).await;
    check.unwrap();
}

struct Fx {
    space: String,
    user: String,
    user2: String,
    bot: String,
    thread: String,
    task: String,
    run: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let org = format!("org_{tag}");
    let space = format!("space_{tag}");
    let user = format!("user_{tag}");
    let user2 = format!("user2_{tag}");
    let bot = format!("bot_{tag}");
    let thread = format!("thread_{tag}");
    let task = format!("task_{tag}");
    let run = format!("run_{tag}");
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1,$1,'T',now())"#)
        .bind(&org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'T')"#)
        .bind(&space).bind(&org).execute(pool).await.unwrap();
    for id in [&user, &user2] {
        sqlx::query(r#"INSERT INTO "user" ("id","name","email","updatedAt") VALUES ($1,'T',$2,now())"#)
            .bind(id).bind(format!("{id}@example.test")).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO "member" (id,"organizationId","userId",role,"createdAt") VALUES ($1,$2,$3,'owner',now())"#)
            .bind(format!("member_{id}")).bind(&org).bind(id).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO space_members ("id","spaceId","organizationId","userId","createdAt") VALUES ($1,$2,$3,$4,now())"#)
            .bind(format!("sm_{id}")).bind(&space).bind(&org).bind(id).execute(pool).await.unwrap();
    }
    sqlx::query(r#"INSERT INTO bots ("id","spaceId","userId","name","color","conversationMode","updatedAt") VALUES ($1,$2,$3,'T','blue','shared',now())"#)
        .bind(&bot).bind(&space).bind(&user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads ("id","spaceId","botId","userId") VALUES ($1,$2,$3,$4)"#)
        .bind(&thread).bind(&space).bind(&bot).bind(&user).execute(pool).await.unwrap();
    seed_run(pool, &space, &bot, &thread, &task, &run, &user).await;
    Fx { space, user, user2, bot, thread, task, run }
}

async fn seed_run(
    pool: &PgPool,
    space: &str,
    bot: &str,
    thread: &str,
    task: &str,
    run: &str,
    user: &str,
) {
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "threadId", "botId", "userId", status, prompt, "updatedAt") VALUES ($1,$2,$3,$4,$5,'queued','p',now())"#)
        .bind(task).bind(space).bind(thread).bind(bot).bind(user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "updatedAt") VALUES ($1,$2,$3,$4,$5,$6,'queued','chat',now())"#)
        .bind(run).bind(space).bind(bot).bind(thread).bind(task).bind(user).execute(pool).await.unwrap();
}

fn deps(pool: &PgPool, root: &std::path::Path) -> FileDeps {
    FileDeps {
        pool: pool.clone(),
        files: ArtifactFiles::new(root.to_owned()),
        ring: None,
        max_upload_size_bytes: None,
    }
}

fn run_file<'a>(fx: &'a Fx, path: &'a str, bytes: &'a [u8]) -> RunFile<'a> {
    RunFile {
        space_id: &fx.space,
        user_id: &fx.user,
        bot_id: &fx.bot,
        group_id: None,
        run_id: &fx.run,
        path,
        name: None,
        description: None,
        bytes,
    }
}

async fn artifact_rows(pool: &PgPool, space: &str) -> Vec<(String, Option<String>, i32, Option<String>, Option<String>)> {
    sqlx::query(
        r#"SELECT id, "rootArtifactId", version, "memberUserId", "groupId"
           FROM "artifacts" WHERE "spaceId" = $1 ORDER BY version, "createdAt""#,
    )
    .bind(space)
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|row| {
        (
            row.get("id"),
            row.get("rootArtifactId"),
            row.get("version"),
            row.get("memberUserId"),
            row.get("groupId"),
        )
    })
    .collect()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn store_layout_round_trip_and_mode() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "layout").await;
        let files = ArtifactFiles::new(root.clone());
        files
            .write_bytes(&pool, None, &fx.space, "key1", b"sealed-bytes")
            .await
            .unwrap();
        let back = files.read_bytes(&pool, None, &fx.space, "key1").await.unwrap();
        assert_eq!(back, b"sealed-bytes");
        // A fresh store over the same root (the other program's view).
        let other = ArtifactFiles::new(root.clone());
        assert!(other.object_exists(&fx.space, "key1").await);
        assert_eq!(
            other.read_bytes(&pool, None, &fx.space, "key1").await.unwrap(),
            b"sealed-bytes"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = root.join("artifacts").join(&fx.space).join("key1");
            let mode = tokio::fs::metadata(&path).await.unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "stored file mode");
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn same_name_versions_sequential_and_concurrent() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "versions").await;
        let deps = Arc::new(deps(&pool, &root));
        let first = attach_run_file(&deps, run_file(&fx, "out/notes.txt", b"one"), |_, _| Box::pin(async { Ok(()) }))
            .await
            .unwrap();
        let second = attach_run_file(&deps, run_file(&fx, "notes.txt", b"two"), |_, _| Box::pin(async { Ok(()) }))
            .await
            .unwrap();
        assert_ne!(first.artifact_id, second.artifact_id);
        // Five at once: the family lock serializes them into 3..=7.
        let mut handles = Vec::new();
        for n in 0..5 {
            let deps = deps.clone();
            let fx_run = fx.run.clone();
            let fx_space = fx.space.clone();
            let fx_user = fx.user.clone();
            let fx_bot = fx.bot.clone();
            handles.push(tokio::spawn(async move {
                let fx2 = Fx {
                    space: fx_space,
                    user: fx_user,
                    user2: String::new(),
                    bot: fx_bot,
                    thread: String::new(),
                    task: String::new(),
                    run: fx_run,
                };
                attach_run_file(&deps, run_file(&fx2, "notes.txt", format!("c{n}").as_bytes()), |_, _| Box::pin(async { Ok(()) }))
                    .await
                    .map(|attached| attached.artifact_id)
            }));
        }
        for handle in handles {
            handle.await.unwrap().unwrap();
        }
        let rows = artifact_rows(&pool, &fx.space).await;
        assert_eq!(rows.len(), 7);
        let versions: Vec<i32> = rows.iter().map(|row| row.2).collect();
        assert_eq!(versions, vec![1, 2, 3, 4, 5, 6, 7]);
        let root_id = rows[0].0.clone();
        assert!(
            rows[1..].iter().all(|row| row.1.as_deref() == Some(root_id.as_str())),
            "one family root: {rows:?}"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn private_group_and_helper_member_scoping() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "scope").await;
        let deps = deps(&pool, &root);

        // Private member chat: the file is that member's alone.
        let member_thread = "thread_scope_member";
        sqlx::query(r#"INSERT INTO threads ("id","spaceId","memberBotId","memberUserId","userId") VALUES ($1,$2,$3,$4,$4)"#)
            .bind(member_thread).bind(&fx.space).bind(&fx.bot).bind(&fx.user2)
            .execute(&pool).await.unwrap();
        seed_run(&pool, &fx.space, &fx.bot, member_thread, "task_scope_m", "run_scope_m", &fx.user2).await;
        let member_run = Fx { run: "run_scope_m".to_owned(), ..Fx {
            space: fx.space.clone(), user: fx.user.clone(), user2: fx.user2.clone(),
            bot: fx.bot.clone(), thread: fx.thread.clone(), task: fx.task.clone(), run: fx.run.clone(),
        }};
        attach_run_file(&deps, run_file(&member_run, "diary.txt", b"d"), |_, _| Box::pin(async { Ok(()) }))
            .await
            .unwrap();

        // Group chat: groupId carried, no member.
        let group = "group_scope";
        sqlx::query(r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt", pinned) VALUES ($1,$2,$3,'G',now(),now(),false)"#)
            .bind(group).bind(&fx.space).bind(&fx.user)
            .execute(&pool).await.unwrap();
        let group_thread = "thread_scope_group";
        // Group threads carry no botId (threads_owner_chk); the
        // bot joins through chat_group_members.
        sqlx::query(r#"INSERT INTO threads ("id","spaceId","groupId","userId") VALUES ($1,$2,$3,$4)"#)
            .bind(group_thread).bind(&fx.space).bind(group).bind(&fx.user)
            .execute(&pool).await.unwrap();
        seed_run(&pool, &fx.space, &fx.bot, group_thread, "task_scope_g", "run_scope_g", &fx.user).await;
        let mut group_file = run_file(&fx, "group.txt", b"g");
        group_file.run_id = "run_scope_g";
        group_file.group_id = Some(group);
        attach_run_file(&deps, group_file, |_, _| Box::pin(async { Ok(()) })).await.unwrap();

        // Helper run: started by a message in the member chat.
        let helper_thread = "thread_scope_helper";
        sqlx::query(r#"INSERT INTO threads ("id","spaceId","helperBotId","userId") VALUES ($1,$2,$3,$4)"#)
            .bind(helper_thread).bind(&fx.space).bind(&fx.bot).bind(&fx.user)
            .execute(&pool).await.unwrap();
        seed_run(&pool, &fx.space, &fx.bot, helper_thread, "task_scope_h", "run_scope_h", &fx.user).await;
        sqlx::query(r#"INSERT INTO messages (id, "threadId", seq, role, blocks) VALUES ('msg_scope_src',$1,1,'user','[]'::jsonb)"#)
            .bind(member_thread).execute(&pool).await.unwrap();
        sqlx::query(r#"UPDATE runs SET "sourceMessageId" = 'msg_scope_src' WHERE id = 'run_scope_h'"#)
            .execute(&pool).await.unwrap();
        let mut helper_file = run_file(&fx, "helper.txt", b"h");
        helper_file.run_id = "run_scope_h";
        attach_run_file(&deps, helper_file, |_, _| Box::pin(async { Ok(()) })).await.unwrap();

        let rows = artifact_rows(&pool, &fx.space).await;
        let by_name: std::collections::HashMap<String, (Option<String>, Option<String>)> = sqlx::query(
            r#"SELECT name, "memberUserId", "groupId" FROM "artifacts" WHERE "spaceId" = $1"#,
        )
        .bind(&fx.space)
        .fetch_all(&pool)
        .await
        .unwrap()
        .iter()
        .map(|row| (row.get("name"), (row.get("memberUserId"), row.get("groupId"))))
        .collect();
        assert_eq!(by_name["diary.txt"], (Some(fx.user2.clone()), None));
        assert_eq!(by_name["group.txt"], (None, Some(group.to_owned())));
        assert_eq!(by_name["helper.txt"], (Some(fx.user2.clone()), None));
        assert_eq!(rows.len(), 3);
    })
    .await;
}

/// A fabricated serialization-failure database error for the
/// retry classifier (40001 = TS's retryable class too).
#[derive(Debug, thiserror::Error)]
#[error("forced conflict for test")]
struct ConflictProbe;

impl sqlx::error::DatabaseError for ConflictProbe {
    fn message(&self) -> &str {
        "forced conflict for test"
    }
    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }
    fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some("40001".into())
    }
    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }
    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }
    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn also_failure_removes_and_conflict_retries() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "also").await;
        let deps = deps(&pool, &root);

        // also fails plainly: no row, no file.
        let failed = attach_run_file(&deps, run_file(&fx, "gone.txt", b"x"), |_, _| Box::pin(async {
            Err(AttachError::Message("also said no".to_owned()))
        }))
        .await;
        assert!(matches!(failed, Err(AttachError::Message(_))));
        assert!(artifact_rows(&pool, &fx.space).await.is_empty());
        let file_count = std::fs::read_dir(root.join("artifacts").join(&fx.space))
            .map(|entries| entries.filter_map(|e| e.ok()).count())
            .unwrap_or(0);
        assert_eq!(file_count, 0, "the staged file was removed");

        // also conflicts once (40001): the whole transaction
        // repeats, also included, and lands exactly one row/file.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_also = calls.clone();
        let attached = attach_run_file(&deps, run_file(&fx, "kept.txt", b"data"), move |_, _| {
            let calls = calls_in_also.clone();
            Box::pin(async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(AttachError::Db(rakazo_db::DbError::Sqlx(
                        sqlx::Error::Database(Box::new(ConflictProbe)),
                    )));
                }
                Ok(())
            })
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "also ran again after the conflict");
        let rows = artifact_rows(&pool, &fx.space).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, attached.artifact_id);
        let stored_key: String =
            sqlx::query_scalar(r#"SELECT "storageKey" FROM "artifacts" WHERE id = $1"#)
                .bind(&attached.artifact_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let back = deps
            .files
            .read_bytes(&pool, None, &fx.space, &stored_key)
            .await
            .unwrap();
        assert_eq!(back, b"data");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn refusals_and_office_name() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "refuse").await;
        let deps = deps(&pool, &root);

        // Windows path: the name is the last part, type unsupported.
        let err = attach_run_file(&deps, run_file(&fx, "C:\\notes\\evil.exe", b"x"), |_, _| Box::pin(async { Ok(()) }))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Unsupported attachment type for evil.exe");

        // Too large for the configured limit.
        let small = FileDeps {
            max_upload_size_bytes: Some(2 * 1024 * 1024),
            ..deps.clone()
        };
        let big = vec![b'x'; 2 * 1024 * 1024 + 1];
        let err = attach_run_file(&small, run_file(&fx, "big.txt", &big), |_, _| Box::pin(async { Ok(()) }))
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("file exceeds the "),
            "too-large text: {err}"
        );
        assert!(err.to_string().ends_with("attachment limit"), "{err}");

        // Office name takes its type's own extension.
        let mut office = run_file(&fx, "invoice.docx", b"doc");
        office.name = Some("Invoice.docm");
        let attached = attach_run_file(&deps, office, |_, _| Box::pin(async { Ok(()) })).await.unwrap();
        let stored_name: String = sqlx::query_scalar(r#"SELECT name FROM "artifacts" WHERE id = $1"#)
            .bind(&attached.artifact_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored_name, "Invoice.docx");
        assert_eq!(attached.block["kind"], "file");
        assert_eq!(attached.block["name"], "Invoice.docx");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn signal_sent_once_after_commit() {
    with_database(|pool, root| async move {
        let fx = seed(&pool, "signal").await;
        let deps = deps(&pool, &root);
        let mut listener = PgListener::connect_with(&pool).await.unwrap();
        listener.listen("rakazo_events").await.unwrap();
        attach_run_file(&deps, run_file(&fx, "ping.txt", b"p"), |_, _| Box::pin(async { Ok(()) }))
            .await
            .unwrap();
        let note = tokio::time::timeout(std::time::Duration::from_secs(5), listener.recv())
            .await
            .expect("signal within timeout")
            .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(note.payload()).unwrap();
        assert_eq!(envelope["topic"], format!("space-changes:{}", fx.space));
        assert_eq!(envelope["payload"], "artifacts");
        // No second artifacts signal follows the one commit.
        let second = tokio::time::timeout(std::time::Duration::from_millis(400), listener.recv()).await;
        assert!(second.is_err(), "exactly one signal: {second:?}");
    })
    .await;
}
