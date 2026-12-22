//! TOOL-16 file tools over PostgreSQL with a fake
//! sandbox provider: path rules on own and team
//! computers, paged reads, pictures, stopped reads
//! without a start, and the atomic attach. All
//! `#[ignore]`d: run with `TEST_DATABASE_URL` set
//! and `--ignored --test-threads=1`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::computers::{ComputerFileEntry, ComputerRef, PortableFile, SandboxProvider};
use rakazo_adapters::types::{AbortSignal, AdapterContext};
use rakazo_computers::home::{HomeStore, LocalHomeStore};
use rakazo_computers::provider_core::ProviderCore;
use rakazo_computers::router::RoutedProvider;
use rakazo_computers::start::{AllowAllLimits, ComputerDeps};
use rakazo_computers::stub_provider::StubProvider;
use rakazo_db::approval_settings::{
    AutoReviewPreference, AutoReviewUpdate, MemberScope, save_preference,
};
use rakazo_db::artifact_files::ArtifactFiles;
use rakazo_db::queue::PgJobQueue;
use rakazo_page_kit::client::FakeOutcome;
use rakazo_page_kit::{FakeRender, Render};
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::RunToolExecutor;
use rakazo_worker::run_tools::gate::decide::PersonGate;
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{ToolCall, ToolError};
use rakazo_worker::run_tools::{files, register_areas};

#[path = "../../api/src/pg_test_schema.rs"]
mod pg_test_schema;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

struct Fx {
    org: String,
    user: String,
    user2: String,
    space: String,
    bot1: String,
    bot2: String,
    thread1: String,
    thread2: String,
    team: String,
    dedicated: String,
    task: String,
    run_id: String,
    run2_id: String,
    attempt_id: String,
    home_root: PathBuf,
    artifacts_root: PathBuf,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        user2: format!("user2_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot1: format!("bot1_{tag}_{run}"),
        bot2: format!("bot2_{tag}_{run}"),
        thread1: format!("thread1_{tag}_{run}"),
        thread2: format!("thread2_{tag}_{run}"),
        team: format!("computer_team_{tag}_{run}"),
        dedicated: format!("computer_ded_{tag}_{run}"),
        task: format!("task_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
        run2_id: format!("run2_{tag}_{run}"),
        attempt_id: format!("attempt_{tag}_{run}"),
        home_root: std::env::temp_dir().join(format!("rakazo-ft-home-{tag}-{run}")),
        artifacts_root: std::env::temp_dir().join(format!("rakazo-ft-art-{tag}-{run}")),
    };
    let team_home = format!("team-{}", fx.space);
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    for user in [&fx.user, &fx.user2] {
        sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
            .bind(user).bind(format!("{user}@example.test")).execute(pool).await.unwrap();
    }
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    for (member, user) in [
        (format!("member_{}", fx.user), &fx.user),
        (format!("member_{}", fx.user2), &fx.user2),
    ] {
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
            .bind(&member).bind(&fx.org).bind(user).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(format!("sm_{user}")).bind(&fx.space).bind(&fx.org).bind(user).execute(pool).await.unwrap();
    }
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, state,
           "homeRevision", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'team', $4, $4, 'fake', 'stopped', 'rev1', now(), now())"#,
    )
    .bind(&fx.team).bind(&fx.space).bind(&fx.user).bind(&team_home)
    .execute(pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, state,
           "homeRevision", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'dedicated', $4, $4, 'fake', 'stopped', 'rev1', now(), now())"#,
    )
    .bind(&fx.dedicated).bind(&fx.space).bind(&fx.user).bind(&fx.bot1)
    .execute(pool).await.unwrap();
    for bot in [&fx.bot1, &fx.bot2] {
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#,
        )
        .bind(bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    }
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&fx.thread1)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&fx.bot1)
    .execute(pool)
    .await
    .unwrap();
    // A member thread pairs memberBotId with memberUserId.
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "memberBotId", "memberUserId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(&fx.thread2)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&fx.bot2)
    .bind(&fx.user2)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
        .bind(&fx.team)
        .bind(&fx.bot1)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
        .bind(&fx.team)
        .bind(&fx.bot2)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot1).bind(&fx.thread1).bind(&fx.user)
        .execute(pool).await.unwrap();
    for (run_id, thread) in [(&fx.run_id, &fx.thread1), (&fx.run2_id, &fx.thread2)] {
        sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "leaseExpiresAt", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now() + interval '1 hour', now(), now())"#)
            .bind(run_id).bind(&fx.space).bind(&fx.bot1).bind(thread).bind(&fx.task).bind(&fx.user)
            .execute(pool).await.unwrap();
    }
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&fx.attempt_id).bind(&fx.run_id).execute(pool).await.unwrap();
    fx
}

struct Knobs {
    bot: String,
    thread: String,
    run_id: String,
    computer_off: bool,
    model_sees: bool,
    private_member: Option<String>,
}

fn scope(fx: &Fx, knobs: &Knobs) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: knobs.run_id.clone(),
            task_id: Some(fx.task.clone()),
            attempt_id: Some(fx.attempt_id.clone()),
            space_id: fx.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: knobs.bot.clone(),
            bot_name: "B".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: fx.user.clone(),
            thread_id: knobs.thread.clone(),
            group_id: None,
            private_member_id: knobs.private_member.clone(),
            trigger: "user".to_owned(),
            routine_id: None,
            source_message_id: None,
            client_nonce: None,
            timezone: None,
        },
        source: RunSource::OwnerStarted,
        lease: Some(RunLease {
            owner: "worker-test".to_owned(),
            fence: 7,
            copy_fence: 1,
        }),
        disabled_tools: HashSet::new(),
        canonical: true,
        user_computer_owner: None,
        user_computer: Default::default(),
        user_computer_connected: false,
        phone_app_usage: false,
        owner_computer_routine: false,
        user_computer_shell: false,
        user_computer_screen: false,
        media_images_enabled: false,
        media_video_enabled: false,
        has_teammates: false,
        agent_connections_enabled: false,
        payment_wallet_connected: false,
        has_groups: false,
        group_reply_optional: false,
        cloud_agent_configured: false,
        cloud_agent_cleanup: false,
        phone_read_enabled: false,
        phone_place_enabled: false,
        computer_off: knobs.computer_off,
        model_sees_images: knobs.model_sees,
        graphical_tools_allowed: false,
        in_computer_mode: false,
        page_browser_allowed: false,
        team_chat_broadcast: false,
        team_chat_links: false,
        team_chat_delete: false,
        email_inbox: false, email_send: false, email_claim: false,
    }
}

fn team_knobs(fx: &Fx) -> Knobs {
    Knobs {
        bot: fx.bot1.clone(),
        thread: fx.thread1.clone(),
        run_id: fx.run_id.clone(),
        computer_off: false,
        model_sees: false,
        private_member: None,
    }
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    knobs: &Knobs,
    stub: Arc<StubProvider>,
    render: Arc<dyn Render>,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    // Auto-approve, as the owner-started harness does.
    let mut tx = pool.begin().await.unwrap();
    save_preference(
        &mut tx,
        &MemberScope {
            user_id: &fx.user,
            space_id: &fx.space,
        },
        AutoReviewUpdate {
            enabled: None,
            skip_approvals: Some(true),
        },
        AutoReviewPreference {
            enabled: true,
            skip_approvals: false,
        },
        None,
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let provider = Arc::new(RoutedProvider::from(ProviderCore::Stub(stub)));
    let home: Arc<dyn HomeStore> = Arc::new(LocalHomeStore::new(fx.home_root.clone()));
    let lifecycle = Arc::new(ComputerDeps {
        pool: pool.clone(),
        sandbox: provider,
        home,
        limits: Arc::new(AllowAllLimits),
        jobs: Arc::new(PgJobQueue::new(pool.clone())),
        ring: None,
    });
    let mut deps = ToolDeps::from_pool(pool.clone(), None).with_computer_lifecycle(Some(lifecycle));
    deps.files = ArtifactFiles::new(fx.artifacts_root.clone());
    deps.render = render;
    let mut registrar = ToolRegistrar::default();
    register_areas(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx, knobs),
        AbortSignal::new(),
        Default::default(),
    ));
    let registry = Registry::build(registrar, Arc::clone(&ctx))
        .await
        .expect("registry builds");
    ctx.set_offered(registry.offered.clone());
    let executor = Arc::new(RunToolExecutor::new(
        Arc::clone(&ctx),
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        Arc::new(PersonGate::new(None)),
    ));
    (executor, ctx)
}

/// A fresh executor over the same context, as a
/// retried job builds: occurrence numbering starts
/// over, so the same call derives the same effect key.
async fn retry_executor(ctx: &Arc<RunToolContext>) -> Arc<RunToolExecutor> {
    let mut registrar = ToolRegistrar::default();
    register_areas(&mut registrar, &ctx.deps);
    let registry = Registry::build(registrar, Arc::clone(ctx))
        .await
        .expect("registry builds");
    Arc::new(RunToolExecutor::new(
        Arc::clone(ctx),
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        Arc::new(PersonGate::new(None)),
    ))
}

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall {
        name: name.to_owned(),
        args,
        execution_id: format!("exec-{}", nonce()),
        effect_id: None,
        effect_key: String::new(),
        observer: None,
        previously_started: false,
    }
}

fn call_key(name: &str, args: Value, key: &str) -> ToolCall {
    ToolCall {
        effect_key: key.to_owned(),
        ..call(name, args)
    }
}

async fn seed_box(stub: &StubProvider, home_key: &str, path: &str, content: &[u8]) {
    // The fake box must exist before files can land in it.
    let _ = stub
        .provision(
            rakazo_adapters::computers::ProvisionRequest {
                bot_id: home_key.to_owned(),
                home_path: "/home/rakazo".to_owned(),
                ..Default::default()
            },
            &AdapterContext::new("t", "s", "u"),
        )
        .await;
    let reference = ComputerRef {
        id: format!("fake-{home_key}"),
        bot_id: home_key.to_owned(),
        kind: "fake".to_owned(),
        provider_ref: format!("fake-{home_key}"),
        fresh: None,
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    };
    stub.write_file(
        &reference,
        PortableFile {
            path: path.to_owned(),
            content: content.to_vec(),
            executable: false,
        },
        &AdapterContext::new("t", "s", "u"),
    )
    .await
    .unwrap();
}

async fn box_read(stub: &StubProvider, home_key: &str, path: &str) -> Option<Vec<u8>> {
    let reference = ComputerRef {
        id: format!("fake-{home_key}"),
        bot_id: home_key.to_owned(),
        kind: "fake".to_owned(),
        provider_ref: format!("fake-{home_key}"),
        fresh: None,
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    };
    stub.read_file(&reference, path, &AdapterContext::new("t", "s", "u"), None)
        .await
        .ok()
}

fn team_home(fx: &Fx) -> String {
    format!("team-{}", fx.space)
}

fn count_files(dir: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() { count_files(&path) } else { 1 }
        })
        .sum()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paths_on_team_and_own_computers() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "paths").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let home = team_home(&fx);
        seed_box(
            &stub,
            &home,
            &format!("bots/{}/notes/a.txt", fx.bot1),
            b"team-a",
        )
        .await;
        seed_box(&stub, &home, "notes/a.txt", b"root-a-txt").await;
        seed_box(&stub, &home, "notes/root.txt", b"root-a").await;
        seed_box(&stub, &home, "shared/s.txt", b"shared-a").await;
        seed_box(
            &stub,
            &home,
            &format!("bots/{}/notes/b.txt", fx.bot2),
            b"other-b",
        )
        .await;
        seed_box(&stub, &fx.bot1, "notes/own.txt", b"own-a").await;
        let render: Arc<dyn Render> = Arc::new(FakeRender::new());
        let (executor, _ctx) =
            make_executor(&pool, &fx, &team_knobs(&fx), stub.clone(), render).await;
        // Relative lands in the bot folder; a leading
        // slash names the root; shared is the common folder.
        for (path, expected) in [
            ("notes/a.txt", "team-a"),
            ("/notes/a.txt", "root-a-txt"),
            ("/notes/root.txt", "root-a"),
            ("shared/s.txt", "shared-a"),
            ("~/notes/root.txt", "root-a"),
            ("/home/rakazo/notes/root.txt", "root-a"),
        ] {
            let outcome = executor
                .execute(call("read_file", json!({ "path": path })))
                .await
                .unwrap();
            assert_eq!(
                outcome.value["content"],
                json!(expected),
                "path {path}: {}",
                outcome.value
            );
        }
        // Team root inspection reads another bot's folder
        // (the upload path is the one that refuses it).
        let outcome = executor
            .execute(call(
                "read_file",
                json!({ "path": format!("bots/{}/notes/b.txt", fx.bot2) }),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value["content"], json!("other-b"));
        // `..` never leaves the folder.
        let outcome = executor
            .execute(call("read_file", json!({ "path": "../escape.txt" })))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["error"],
            json!("Path escapes the computer workspace")
        );
        // Listing shows paths as the model writes them.
        let outcome = executor
            .execute(call("list_files", json!({ "path": "notes" })))
            .await
            .unwrap();
        let shown: Vec<String> = outcome.value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["path"].as_str().map(str::to_owned))
            .collect();
        assert!(shown.contains(&"notes/a.txt".to_owned()), "{shown:?}");
        let outcome = executor
            .execute(call("list_files", json!({ "path": "/notes" })))
            .await
            .unwrap();
        let shown_root: Vec<String> = outcome.value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["path"].as_str().map(str::to_owned))
            .collect();
        assert!(
            shown_root.contains(&"notes/root.txt".to_owned()),
            "{shown_root:?}"
        );
        assert_eq!(outcome.value["path"], json!("/notes"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paging_and_long_line_cut() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "paging").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let home = team_home(&fx);
        let text: String = (1..=300).map(|line| format!("line {line}\n")).collect();
        seed_box(
            &stub,
            &home,
            &format!("bots/{}/notes/long.txt", fx.bot1),
            text.as_bytes(),
        )
        .await;
        let render: Arc<dyn Render> = Arc::new(FakeRender::new());
        let (executor, _ctx) =
            make_executor(&pool, &fx, &team_knobs(&fx), stub.clone(), render).await;
        let mut chunks: Vec<String> = Vec::new();
        let mut offset: Option<Value> = None;
        for _ in 0..10 {
            let mut args = json!({ "path": "notes/long.txt", "limit": 50 });
            if let Some(next) = &offset {
                args["offset"] = next.clone();
            }
            let outcome = executor.execute(call("read_file", args)).await.unwrap();
            assert!(outcome.value.get("error").is_none(), "{}", outcome.value);
            chunks.push(outcome.value["content"].as_str().unwrap().to_owned());
            match outcome.value.get("nextOffset") {
                Some(next) => offset = Some(next.clone()),
                None => break,
            }
        }
        assert_eq!(chunks.join("\n"), text);
        // A line longer than the result limit is cut on
        // a character boundary and says so.
        let long_line = format!("{}é{}\n", "x".repeat(200), "y".repeat(20_000));
        seed_box(
            &stub,
            &home,
            &format!("bots/{}/notes/wide.txt", fx.bot1),
            long_line.as_bytes(),
        )
        .await;
        let outcome = executor
            .execute(call("read_file", json!({ "path": "notes/wide.txt" })))
            .await
            .unwrap();
        let serialized = serde_json::to_string(&outcome.value).unwrap();
        assert!(
            serialized.encode_utf16().count() <= 12_000,
            "serialized too long"
        );
        assert!(outcome.value["note"].as_str().unwrap().contains("is cut"));
        assert!(
            outcome.value["content"]
                .as_str()
                .unwrap()
                .starts_with("xxx")
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn offering_off_and_write_starts() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "offer").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let render: Arc<dyn Render> = Arc::new(FakeRender::new());
        // Computer off: none of the four is offered.
        let mut off = team_knobs(&fx);
        off.computer_off = true;
        let (_executor, ctx) = make_executor(&pool, &fx, &off, stub.clone(), render.clone()).await;
        for name in ["list_files", "read_file", "write_file", "attach_file"] {
            assert!(!ctx.is_offered(name), "{name} offered while off");
        }
        // On: all four offered, and write_file starts the computer.
        let (executor, ctx) =
            make_executor(&pool, &fx, &team_knobs(&fx), stub.clone(), render).await;
        for name in ["list_files", "read_file", "write_file", "attach_file"] {
            assert!(ctx.is_offered(name), "{name} not offered");
        }
        let outcome = executor
            .execute(call(
                "write_file",
                json!({ "path": "notes/made.txt", "content": "made it" }),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value["ok"], json!(true), "{}", outcome.value);
        assert_eq!(outcome.value["path"], json!("notes/made.txt"));
        assert!(ctx.computer.as_ref().unwrap().started().is_some());
        let home = team_home(&fx);
        assert_eq!(
            box_read(&stub, &home, &format!("bots/{}/notes/made.txt", fx.bot1)).await,
            Some(b"made it".to_vec())
        );
        // Default path (the handler's own default,
        // past the executor's schema validation) and a
        // read back through the executor.
        let direct = files::write::write_file(
            ctx.clone(),
            call("write_file", json!({ "content": "defaulted" })),
        )
        .await
        .unwrap();
        assert_eq!(
            direct.value["path"],
            json!("notes/result.txt"),
            "{}",
            direct.value
        );
        let outcome = executor
            .execute(call("read_file", json!({ "path": "notes/result.txt" })))
            .await
            .unwrap();
        assert_eq!(outcome.value["content"], json!("defaulted"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn stopped_snapshot_answers_without_starting() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "stopped").await;
        sqlx::query(
            r#"UPDATE computers SET kind = 'boat', state = 'suspended', "providerRef" = 'boat-ref-1'
               WHERE id = $1"#,
        )
        .bind(&fx.team)
        .execute(&pool)
        .await
        .unwrap();
        let stub = Arc::new(StubProvider::new("boat"));
        *stub.stopped_read.lock().unwrap() = Some(Ok(b"from snapshot".to_vec()));
        *stub.stopped_list.lock().unwrap() = Some(vec![ComputerFileEntry {
            path: format!("bots/{}/notes/snap.txt", fx.bot1),
            kind: "file".to_owned(),
            size: 13,
            executable: false,
        }]);
        let render: Arc<dyn Render> = Arc::new(FakeRender::new());
        let (executor, ctx) =
            make_executor(&pool, &fx, &team_knobs(&fx), stub.clone(), render).await;
        let outcome = executor
            .execute(call("read_file", json!({ "path": "notes/snap.txt" })))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["content"],
            json!("from snapshot"),
            "{}",
            outcome.value
        );
        let outcome = executor
            .execute(call("list_files", json!({ "path": "notes" })))
            .await
            .unwrap();
        assert_eq!(outcome.value["entries"][0]["path"], json!("notes/snap.txt"));
        assert!(
            ctx.computer.as_ref().unwrap().started().is_none(),
            "stopped reads started the computer"
        );
        assert!(stub.recorded().contains(&"readStoppedFile".to_owned()));
        assert!(stub.recorded().contains(&"listStoppedFiles".to_owned()));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn stopped_without_snapshot_starts_and_imports_home() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "homeimp").await;
        sqlx::query(
            r#"UPDATE computers SET kind = 'boat', state = 'suspended', "providerRef" = 'boat-ref-2'
               WHERE id = $1"#,
        )
        .bind(&fx.team)
        .execute(&pool)
        .await
        .unwrap();
        let home = team_home(&fx);
        let store = LocalHomeStore::new(fx.home_root.clone());
        store
            .write_file(
                &home,
                &format!("bots/{}/notes/home.txt", fx.bot1),
                b"from home",
            )
            .await
            .unwrap();
        let stub = Arc::new(StubProvider::new("boat"));
        let render: Arc<dyn Render> = Arc::new(FakeRender::new());
        let (executor, ctx) =
            make_executor(&pool, &fx, &team_knobs(&fx), stub.clone(), render).await;
        // The provider cannot answer stopped reads, so
        // the start imports the stored home and the
        // file reads from there.
        let outcome = executor
            .execute(call("read_file", json!({ "path": "notes/home.txt" })))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["content"],
            json!("from home"),
            "{}",
            outcome.value
        );
        assert!(ctx.computer.as_ref().unwrap().started().is_some());
    })
    .await;
}

fn tiny_png() -> Vec<u8> {
    let mut png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&1u32.to_be_bytes());
    png.extend_from_slice(&1u32.to_be_bytes());
    png.extend_from_slice(&[0u8; 12]);
    png
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn image_vision_and_over_limit() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "image").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let home = team_home(&fx);
        seed_box(&stub, &home, &format!("bots/{}/pic.png", fx.bot1), &tiny_png()).await;
        let render: Arc<dyn Render> = Arc::new(FakeRender::new());
        // Text-only model: the short note, no pixels.
        let (executor, _ctx) =
            make_executor(&pool, &fx, &team_knobs(&fx), stub.clone(), render.clone()).await;
        let outcome = executor
            .execute(call("read_file", json!({ "path": "pic.png" })))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["error"],
            json!("This is an image, and this bot's model cannot see images. Pick a vision-capable model to look at it.")
        );
        assert_eq!(outcome.value["mimeType"], json!("image/png"));
        // Vision model: described dimensions, pixels ride along.
        let fake = Arc::new(FakeRender::new());
        fake.script(
            "model_picture",
            Ok(FakeOutcome {
                value: json!({ "mimeType": "image/png" }),
                parts: vec![tiny_png()],
            }),
        )
        .await;
        let render2: Arc<dyn Render> = fake;
        let mut vision = team_knobs(&fx);
        vision.model_sees = true;
        let (executor, _ctx) = make_executor(&pool, &fx, &vision, stub.clone(), render2).await;
        let outcome = executor
            .execute(call("read_file", json!({ "path": "pic.png" })))
            .await
            .unwrap();
        assert_eq!(outcome.value["width"], json!(1), "{}", outcome.value);
        assert_eq!(outcome.value["height"], json!(1));
        assert_eq!(outcome.value["mimeType"], json!("image/png"));
        assert!(outcome.value.get("error").is_none());
        // Over the picture limit: the shell hint with a
        // smaller copy name.
        let mut big = tiny_png();
        big.resize(10 * 1024 * 1024 + 1, 0);
        seed_box(&stub, &home, &format!("bots/{}/big.png", fx.bot1), &big).await;
        let (executor, _ctx) =
            make_executor(&pool, &fx, &team_knobs(&fx), stub.clone(), render).await;
        let outcome = executor
            .execute(call("read_file", json!({ "path": "big.png" })))
            .await
            .unwrap();
        let error = outcome.value["error"].as_str().unwrap_or_default();
        assert!(error.contains("image is over 10 MB"), "{error}");
        assert!(error.contains("big.png-small.jpg"), "{error}");
        assert!(error.contains("-resize 2000x2000"), "{error}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn attach_commits_once_and_replays() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "attach").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let home = team_home(&fx);
        seed_box(&stub, &home, &format!("bots/{}/report.txt", fx.bot1), b"quarterly\nnumbers\n").await;
        let render: Arc<dyn Render> = Arc::new(FakeRender::new());
        let (executor, ctx) = make_executor(&pool, &fx, &team_knobs(&fx), stub.clone(), render).await;
        let first = executor
            .execute(call_key(
                "attach_file",
                json!({ "path": "report.txt", "name": "Report", "description": "Quarterly numbers" }),
                "attach-key-1",
            ))
            .await
            .unwrap();
        assert_eq!(first.value["ok"], json!(true), "{}", first.value);
        assert_eq!(first.value["path"], json!("report.txt"));
        assert_eq!(first.value["content"], json!("quarterly\nnumbers\n"));
        let artifact_id = first.value["artifactId"].as_str().unwrap().to_owned();
        // The same call again after a break (a fresh
        // executor): the stored result, one message.
        let resumed = retry_executor(&ctx).await;
        let second = resumed
            .execute(call(
                "attach_file",
                json!({ "path": "report.txt", "name": "Report", "description": "Quarterly numbers" }),
            ))
            .await
            .unwrap();
        assert_eq!(second.value["artifactId"], json!(artifact_id), "{}", second.value);
        let messages: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM messages WHERE "threadId" = $1"#)
            .bind(&fx.thread1)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(messages, 1);
        let artifacts: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM artifacts WHERE "spaceId" = $1"#)
            .bind(&fx.space)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(artifacts, 1);
        let (name, description, member): (String, Option<String>, Option<String>) =
            sqlx::query_as(r#"SELECT name, description, "memberUserId" FROM artifacts WHERE id = $1"#)
                .bind(&artifact_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(name, "Report");
        assert_eq!(description.as_deref(), Some("Quarterly numbers"));
        assert_eq!(member, None);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn attach_error_texts_and_tx_failure_leaves_no_bytes() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "attacherr").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let home = team_home(&fx);
        seed_box(&stub, &home, &format!("bots/{}/tool.exe", fx.bot1), b"MZ").await;
        let mut big = vec![b'x'; 10 * 1024 * 1024 + 1];
        seed_box(&stub, &home, &format!("bots/{}/huge.txt", fx.bot1), &big).await;
        big.clear();
        seed_box(&stub, &home, &format!("bots/{}/ok.txt", fx.bot1), b"fine").await;
        let render: Arc<dyn Render> = Arc::new(FakeRender::new());
        let (executor, ctx) =
            make_executor(&pool, &fx, &team_knobs(&fx), stub.clone(), render).await;
        let outcome = executor
            .execute(call("attach_file", json!({ "path": "tool.exe" })))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["error"],
            json!("unsupported attachment type"),
            "{}",
            outcome.value
        );
        let outcome = executor
            .execute(call("attach_file", json!({ "path": "huge.txt" })))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["error"],
            json!("file is too large to attach"),
            "{}",
            outcome.value
        );
        let outcome = executor
            .execute(call("attach_file", json!({ "path": "missing.txt" })))
            .await
            .unwrap();
        let error = outcome.value["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("was not found in your home or could not be read"),
            "{error}"
        );
        assert!(
            error.contains(&format!("your home (bots/{})", fx.bot1)),
            "{error}"
        );
        let outcome = executor
            .execute(call("attach_file", json!({ "path": "/tmp/elsewhere.txt" })))
            .await
            .unwrap();
        let error = outcome.value["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("Only files in your home can be attached"),
            "{error}"
        );
        // The effect result cannot commit (no such
        // effect row): the transaction rolls back and
        // the stored bytes are removed.
        let mut ghost = call("attach_file", json!({ "path": "ok.txt" }));
        ghost.effect_id = Some("missing-effect".to_owned());
        let failed = files::attach::attach_file(ctx.clone(), ghost).await;
        assert!(matches!(failed, Err(ToolError::Unknown)), "{failed:?}");
        let artifacts: i64 =
            sqlx::query_scalar(r#"SELECT count(*) FROM artifacts WHERE "spaceId" = $1"#)
                .bind(&fx.space)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(artifacts, 0);
        assert_eq!(
            count_files(&fx.artifacts_root),
            0,
            "stored bytes left behind"
        );
        let messages: i64 =
            sqlx::query_scalar(r#"SELECT count(*) FROM messages WHERE "threadId" = $1"#)
                .bind(&fx.thread1)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(messages, 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn attach_in_private_thread_belongs_to_member() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "member").await;
        sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
            .bind(&fx.dedicated)
            .bind(&fx.bot1)
            .execute(&pool)
            .await
            .unwrap();
        let stub = Arc::new(StubProvider::new("fake"));
        seed_box(&stub, &fx.bot1, "mine.txt", b"member file").await;
        let knobs = Knobs {
            bot: fx.bot1.clone(),
            thread: fx.thread2.clone(),
            run_id: fx.run2_id.clone(),
            computer_off: false,
            model_sees: false,
            private_member: Some(fx.user2.clone()),
        };
        let render: Arc<dyn Render> = Arc::new(FakeRender::new());
        let (executor, _ctx) = make_executor(&pool, &fx, &knobs, stub.clone(), render).await;
        let outcome = executor
            .execute(call("attach_file", json!({ "path": "mine.txt" })))
            .await
            .unwrap();
        assert_eq!(outcome.value["ok"], json!(true), "{}", outcome.value);
        let artifact_id = outcome.value["artifactId"].as_str().unwrap();
        let member: Option<String> =
            sqlx::query_scalar(r#"SELECT "memberUserId" FROM artifacts WHERE id = $1"#)
                .bind(artifact_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(member.as_deref(), Some(fx.user2.as_str()));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn connector_reader_rules() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "conn").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let home = team_home(&fx);
        seed_box(
            &stub,
            &home,
            &format!("bots/{}/data.csv", fx.bot1),
            b"a,b\n1,2\n",
        )
        .await;
        let render: Arc<dyn Render> = Arc::new(FakeRender::new());
        let (_executor, ctx) =
            make_executor(&pool, &fx, &team_knobs(&fx), stub.clone(), render).await;
        let file = files::read_for_connector(&ctx, "data.csv").await.unwrap();
        assert_eq!(file.name, "data.csv");
        assert_eq!(file.mime_type, "text/csv");
        assert_eq!(file.content, b"a,b\n1,2\n");
        let missing = files::read_for_connector(&ctx, "nope.csv")
            .await
            .unwrap_err();
        assert_eq!(
            missing.to_string(),
            "nope.csv was not found on your computer or could not be read"
        );
    })
    .await;
}
