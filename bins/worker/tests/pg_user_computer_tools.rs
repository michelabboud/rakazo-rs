//! ACC-24 own-computer tools through the executor
//! against a fake paired-computer gateway.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use chrono::NaiveDateTime;
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::agent_runtime::AgentToolExecutionObserver;
use rakazo_adapters::paired_computer::protocol::HostComputerRequest;
use rakazo_adapters::paired_computer::{
    ClientError, ConnectedDevice, DeviceSummary, UserDeviceGateway,
};
use rakazo_adapters::types::{AbortSignal, BoxFuture};
use rakazo_db::approval_settings::{
    AutoReviewPreference, AutoReviewUpdate, MemberScope, save_preference,
};
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::{
    RunToolExecutor, build_pg_executor_plain as build_pg_executor,
};
use rakazo_worker::run_tools::facts::UserComputerState;
use rakazo_worker::run_tools::gate::decide::PersonGate;
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::register_areas;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{Finish, ToolCall};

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
    space: String,
    bot: String,
    thread: String,
    task: String,
    run_id: String,
    attempt_id: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        task: format!("task_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
        attempt_id: format!("attempt_{tag}_{run}"),
    };
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{}", fx.user)).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("sm_{}", fx.user)).bind(&fx.space).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, $3, 'blue', 'shared', now(), now())"#)
        .bind(&fx.bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.user)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&fx.attempt_id).bind(&fx.run_id).execute(pool).await.unwrap();
    fx
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Never,
    Ask,
}

struct UcScope {
    owner: Option<String>,
    state: UserComputerState,
    connected: bool,
    shell: bool,
    screen: bool,
    routine: bool,
}

fn scope(fx: &Fx, trigger: &str, uc: &UcScope, routine_id: Option<String>) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: fx.run_id.clone(),
            task_id: Some(fx.task.clone()),
            attempt_id: Some(fx.attempt_id.clone()),
            space_id: fx.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: fx.bot.clone(),
            bot_name: "B".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: fx.user.clone(),
            thread_id: fx.thread.clone(),
            group_id: None,
            private_member_id: None,
            trigger: trigger.to_owned(),
            routine_id,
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
        user_computer_owner: uc.owner.clone(),
        user_computer: uc.state,
        user_computer_connected: uc.connected,
        phone_app_usage: false,
        owner_computer_routine: uc.routine,
        user_computer_shell: uc.shell,
        user_computer_screen: uc.screen,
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
        computer_off: false,
        model_sees_images: false,
        graphical_tools_allowed: false,
        in_computer_mode: false,
        page_browser_allowed: false,
        team_chat_broadcast: false,
        team_chat_links: false,
        team_chat_delete: false,
        email_inbox: false, email_send: false, email_claim: false,
    }
}

struct FakeDevices {
    listed: Vec<DeviceSummary>,
    connected_now: Vec<ConnectedDevice>,
    paired_at: Option<NaiveDateTime>,
    streams: Mutex<VecDeque<Vec<Value>>>,
    requests: Arc<Mutex<Vec<HostComputerRequest>>>,
    execute_requests: Arc<Mutex<Vec<HostComputerRequest>>>,
    hang_execute: Mutex<bool>,
}

impl FakeDevices {
    fn new(listed: Vec<DeviceSummary>, connected_now: Vec<ConnectedDevice>) -> Arc<Self> {
        Arc::new(Self {
            listed,
            connected_now,
            paired_at: Some(
                NaiveDateTime::parse_from_str("2020-01-01 00:00:00", "%Y-%m-%d %H:%M:%S").unwrap(),
            ),
            streams: Mutex::new(VecDeque::new()),
            requests: Arc::new(Mutex::new(Vec::new())),
            execute_requests: Arc::new(Mutex::new(Vec::new())),
            hang_execute: Mutex::new(false),
        })
    }
    fn script(&self, frames: Vec<Value>) {
        self.streams.lock().unwrap().push_back(frames);
    }
    fn script_shell(&self, stdout: &str, code: i64) {
        self.script(vec![json!({})]);
        self.script(vec![
            json!({ "platform": "linux", "shell": "/bin/bash", "home": "/home/u" }),
        ]);
        self.script(vec![
            json!({ "type": "stdout", "data": stdout }),
            json!({ "type": "exit", "code": code }),
        ]);
    }
}

impl UserDeviceGateway for FakeDevices {
    fn connected<'a>(
        &'a self,
        _user_id: &'a str,
        device_id: Option<&'a str>,
    ) -> Pin<
        Box<dyn std::future::Future<Output = Result<Option<ConnectedDevice>, String>> + Send + 'a>,
    > {
        let found = match device_id {
            Some(id) => self
                .connected_now
                .iter()
                .find(|d| d.device_id == id)
                .cloned(),
            None => self.connected_now.first().cloned(),
        };
        Box::pin(async move { Ok(found) })
    }
    fn list<'a>(
        &'a self,
        _user_id: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Vec<DeviceSummary>, String>> + Send + 'a>>
    {
        let listed = self.listed.clone();
        Box::pin(async move { Ok(listed) })
    }
    fn paired_since<'a>(
        &'a self,
        _user_id: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Option<NaiveDateTime>, String>> + Send + 'a>>
    {
        let at = self.paired_at;
        Box::pin(async move { Ok(at) })
    }
    fn request<'a>(
        &'a self,
        _user_id: &'a str,
        request: HostComputerRequest,
        _device_id: Option<&'a str>,
    ) -> Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Pin<Box<dyn Stream<Item = Result<Value, ClientError>> + Send>>,
                        ClientError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        let is_execute = matches!(request, HostComputerRequest::Execute { .. });
        if is_execute {
            self.execute_requests.lock().unwrap().push(request);
        } else {
            self.requests.lock().unwrap().push(request);
        }
        let frames = self.streams.lock().unwrap().pop_front().unwrap_or_default();
        let hang = is_execute && *self.hang_execute.lock().unwrap();
        Box::pin(async move {
            let base = futures::stream::iter(frames.into_iter().map(Ok));
            let stream: Pin<Box<dyn Stream<Item = Result<Value, ClientError>> + Send>> = if hang {
                Box::pin(base.chain(futures::stream::pending()))
            } else {
                Box::pin(base)
            };
            Ok(stream)
        })
    }
}

fn device(id: &str, platform: &str, connected: bool) -> DeviceSummary {
    DeviceSummary {
        device_id: id.to_owned(),
        name: format!("Computer {id}"),
        platform: Some(platform.to_owned()),
        connected,
        bound: Some(true),
        screen_only: false,
    }
}

fn connected_device(id: &str, platform: &str) -> ConnectedDevice {
    ConnectedDevice {
        device_id: id.to_owned(),
        name: format!("Computer {id}"),
        platform: platform.to_owned(),
        screen_only: false,
    }
}

async fn set_mode(pool: &PgPool, fx: &Fx, mode: Mode) {
    if mode == Mode::Ask {
        return;
    }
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
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    trigger: &str,
    mode: Mode,
    uc: &UcScope,
    gateway: Option<Arc<dyn UserDeviceGateway>>,
    routine_id: Option<String>,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    set_mode(pool, fx, mode).await;
    let deps = ToolDeps::from_pool(pool.clone(), None).with_computers(gateway);
    let mut registrar = ToolRegistrar::default();
    register_areas(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx, trigger, uc, routine_id),
        AbortSignal::new(),
        BTreeSet::new(),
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

fn paired_scope(fx: &Fx) -> UcScope {
    UcScope {
        owner: Some(fx.user.clone()),
        state: UserComputerState::Paired,
        connected: true,
        shell: true,
        screen: true,
        routine: false,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_offering_reads_paired_not_connected() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ucoffer").await;
        // Paired but disconnected at turn start: still offered.
        let uc = UcScope {
            connected: false,
            ..paired_scope(&fx)
        };
        let fake = FakeDevices::new(vec![device("dev1", "darwin", false)], vec![]);
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, ctx) =
            make_executor(&pool, &fx, "user", Mode::Never, &uc, Some(gateway), None).await;
        assert!(ctx.is_offered("user_computer_shell"));
        assert!(ctx.is_offered("user_computer_observe"));
        // The call rechecks: disconnected answers unavailable.
        let outcome = executor
            .execute(call("user_computer_shell", json!({ "command": "pwd" })))
            .await
            .unwrap();
        let error = outcome.value["error"].as_str().unwrap_or("");
        assert!(error.contains("not connected"), "{error}");
    })
    .await;
    // Unpaired at turn start: not offered at all.
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ucunpaired").await;
        let uc = UcScope {
            state: UserComputerState::Unpaired,
            connected: false,
            shell: false,
            screen: false,
            ..paired_scope(&fx)
        };
        let fake = FakeDevices::new(vec![], vec![]);
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, ctx) =
            make_executor(&pool, &fx, "user", Mode::Ask, &uc, Some(gateway), None).await;
        assert!(!ctx.is_offered("user_computer_shell"));
        let error = executor
            .execute(call("user_computer_shell", json!({ "command": "pwd" })))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not available"), "{error}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_never_mode_runs_without_a_card() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ucnever").await;
        let fake = FakeDevices::new(
            vec![device("dev1", "linux", true)],
            vec![connected_device("dev1", "linux")],
        );
        fake.script_shell("hi\n", 0);
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, _ctx) = make_executor(
            &pool,
            &fx,
            "user",
            Mode::Never,
            &paired_scope(&fx),
            Some(gateway),
            None,
        )
        .await;
        let outcome = executor
            .execute(call("user_computer_shell", json!({ "command": "echo hi" })))
            .await
            .unwrap();
        assert_eq!(outcome.finish, Finish::Continue);
        assert_eq!(outcome.value["code"], json!(0));
        assert!(outcome.value["stdout"].as_str().unwrap().contains("hi"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_blocked_rule_denies_before_any_request() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ucblocked").await;
        let mut tx = pool.begin().await.unwrap();
        rakazo_db::approval_settings::save_rule(
            &mut tx,
            &MemberScope {
                user_id: &fx.user,
                space_id: &fx.space,
            },
            &rakazo_db::approval_settings::ApprovalRuleInput {
                effect: rakazo_contracts::integrations::ActionApprovalEffect::Deny,
                match_kind: rakazo_contracts::integrations::ActionApprovalMatchKind::Tool,
                match_value: "user_computer_shell".to_owned(),
            },
            None,
            None,
            false,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let fake = FakeDevices::new(
            vec![device("dev1", "linux", true)],
            vec![connected_device("dev1", "linux")],
        );
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, _ctx) = make_executor(
            &pool,
            &fx,
            "user",
            Mode::Ask,
            &paired_scope(&fx),
            Some(gateway),
            None,
        )
        .await;
        let outcome = executor
            .execute(call("user_computer_shell", json!({ "command": "echo hi" })))
            .await
            .unwrap();
        let error = outcome.value["error"].as_str().unwrap_or("");
        assert!(
            error.contains("user_computer_shell is blocked in this space"),
            "{error}"
        );
        assert!(error.contains("tell the user it's blocked"), "{error}");
        assert!(fake.requests.lock().unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_first_call_asks_second_runs_on_consent() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ucconsent").await;
        let fake = FakeDevices::new(
            vec![device("dev1", "linux", true)],
            vec![connected_device("dev1", "linux")],
        );
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, _ctx) =
            make_executor(&pool, &fx, "user", Mode::Ask, &paired_scope(&fx), Some(gateway.clone()), None).await;
        fake.script_shell("first\n", 0);
        let first = executor
            .execute(call("user_computer_shell", json!({ "command": "echo first" })))
            .await
            .unwrap();
        assert_eq!(first.finish, Finish::Pause, "{}", first.value);
        // Answer it, then the continuation runs the stored call.
        sqlx::query(
            r#"UPDATE external_effects SET status = 'approved' WHERE "runId" = $1 AND status = 'intended'"#,
        )
        .bind(&fx.run_id)
        .execute(&pool)
        .await
        .unwrap();
        let replay = build_pg_executor(
            pool.clone(),
            &scope(&fx, "user", &paired_scope(&fx), None),
            None,
            AbortSignal::new(),
            Some(gateway.clone()),
            None,
            None,
        )
        .await
        .unwrap();
        let applied = replay
            .execute(call("user_computer_shell", json!({ "command": "echo first" })))
            .await
            .unwrap();
        assert_eq!(applied.value["code"], json!(0), "{}", applied.value);
        // A later call in the same space runs on the consent.
        fake.script_shell("second\n", 0);
        let (executor2, _ctx2) =
            make_executor(&pool, &fx, "user", Mode::Ask, &paired_scope(&fx), Some(gateway), None).await;
        let second = executor2
            .execute(call("user_computer_shell", json!({ "command": "echo second" })))
            .await
            .unwrap();
        assert_eq!(second.finish, Finish::Continue, "{}", second.value);
        assert_eq!(second.value["code"], json!(0));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_routine_past_outside_content_asks_even_in_never() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ucroutine").await;
        let fake = FakeDevices::new(
            vec![device("dev1", "linux", true)],
            vec![connected_device("dev1", "linux")],
        );
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, ctx) = make_executor(
            &pool,
            &fx,
            "routine",
            Mode::Never,
            &paired_scope(&fx),
            Some(gateway),
            None,
        )
        .await;
        ctx.state.taint_beyond_own_computer();
        let outcome = executor
            .execute(call("user_computer_shell", json!({ "command": "echo hi" })))
            .await
            .unwrap();
        assert_eq!(outcome.finish, Finish::Pause, "{}", outcome.value);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_mismatch_refuses_before_any_card_or_row() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ucmismatch").await;
        // Linux computer: no screen control.
        let fake = FakeDevices::new(
            vec![device("dev1", "linux", true)],
            vec![connected_device("dev1", "linux")],
        );
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, _ctx) = make_executor(
            &pool,
            &fx,
            "user",
            Mode::Ask,
            &paired_scope(&fx),
            Some(gateway),
            None,
        )
        .await;
        // A plan refusal is a model-visible error outcome
        // (the executor's GatePlan::Refuse contract), not
        // a hard error: with the gate fixed, a broken G4
        // would pause for a card here instead.
        let outcome = executor
            .execute(call("user_computer_observe", json!({ "app": "Notes" })))
            .await
            .unwrap();
        assert_eq!(outcome.finish, Finish::Continue, "{}", outcome.value);
        let text = outcome.value["error"].as_str().unwrap_or("");
        assert!(
            text.contains("That computer has no screen control."),
            "{text}"
        );
        assert!(fake.requests.lock().unwrap().is_empty());
        let rows: i64 =
            sqlx::query_scalar(r#"SELECT count(*) FROM external_effects WHERE "runId" = $1"#)
                .bind(&fx.run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_shell_output_keeps_both_ends_and_hides_secrets() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ucbound").await;
        let fake = FakeDevices::new(
            vec![device("dev1", "linux", true)],
            vec![connected_device("dev1", "linux")],
        );
        let mut stdout = "y".repeat(140_000);
        stdout.push_str("abc");
        fake.script(vec![json!({})]);
        fake.script(vec![
            json!({ "platform": "linux", "shell": "/bin/bash", "home": "/home/u" }),
        ]);
        fake.script(vec![
            json!({ "type": "stdout", "data": stdout }),
            json!({ "type": "stderr", "data": format!("def {}", "z".repeat(100)) }),
            json!({ "type": "exit", "code": 0 }),
        ]);
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, ctx) = make_executor(
            &pool,
            &fx,
            "user",
            Mode::Never,
            &paired_scope(&fx),
            Some(gateway),
            None,
        )
        .await;
        ctx.add_secrets(vec!["abcdef".to_owned()]);
        let outcome = executor
            .execute(call("user_computer_shell", json!({ "command": "big" })))
            .await
            .unwrap();
        let stdout = outcome.value["stdout"].as_str().unwrap();
        let stderr = outcome.value["stderr"].as_str().unwrap();
        assert!(stdout.contains("[... output omitted ...]"), "marker kept");
        assert!(stdout.starts_with("yyyy"), "head kept");
        assert!(
            !stdout.contains("abcdef") && !stderr.contains("abcdef"),
            "secret hidden"
        );
        assert!(
            !stdout.ends_with("abc") && !stderr.starts_with("def"),
            "split secret redacted: {stdout:?} {stderr:?}"
        );
        assert!(stdout.contains("[redacted]") || stderr.contains("[redacted]"));
    })
    .await;
}

struct FakeObserver {
    called: Arc<std::sync::atomic::AtomicBool>,
}

impl AgentToolExecutionObserver for FakeObserver {
    fn on_shell_still_running(
        &self,
        _completion: BoxFuture<'_, rakazo_adapters::agent_runtime::ShellCompletion>,
    ) {
        self.called.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_device_code_returns_still_running() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "uccode").await;
        let fake = FakeDevices::new(
            vec![device("dev1", "linux", true)],
            vec![connected_device("dev1", "linux")],
        );
        fake.script(vec![json!({})]);
        fake.script(vec![
            json!({ "platform": "linux", "shell": "/bin/bash", "home": "/home/u" }),
        ]);
        // Execute then override its stream: provision/env consumed above;
        // the execute stream is driven specially below via requests.
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, _ctx) = make_executor(
            &pool,
            &fx,
            "user",
            Mode::Never,
            &paired_scope(&fx),
            Some(gateway),
            None,
        )
        .await;
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut call = call("user_computer_shell", json!({ "command": "login" }));
        call.observer = Some(Arc::new(FakeObserver {
            called: Arc::clone(&called),
        }));
        fake.script(vec![
            json!({ "type": "stdout", "data": "Go to https://example.com/login Code: ABCD-1234" }),
        ]);
        *fake.hang_execute.lock().unwrap() = true;
        let outcome = executor.execute(call).await.unwrap();
        assert_eq!(outcome.value["running"], json!(true), "{}", outcome.value);
        assert_eq!(outcome.value["code"], Value::Null);
        assert!(
            outcome.value["stdout"]
                .as_str()
                .unwrap()
                .contains("example.com")
        );
        assert!(
            called.load(std::sync::atomic::Ordering::SeqCst),
            "observer got the completion"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_cwd_and_argv_reach_the_computer() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "uccwd").await;
        let fake = FakeDevices::new(
            vec![device("dev1", "linux", true)],
            vec![connected_device("dev1", "linux")],
        );
        fake.script_shell("ok\n", 0);
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, _ctx) = make_executor(
            &pool,
            &fx,
            "user",
            Mode::Never,
            &paired_scope(&fx),
            Some(gateway),
            None,
        )
        .await;
        let outcome = executor
            .execute(call(
                "user_computer_shell",
                json!({ "command": "pwd", "cwd": "docs" }),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value["code"], json!(0), "{}", outcome.value);
        {
            let recorded = fake.execute_requests.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            let HostComputerRequest::Execute { command, .. } = &recorded[0] else {
                panic!("execute request");
            };
            assert_eq!(command.argv, vec!["/bin/bash", "-lc", "pwd"]);
            assert_eq!(command.cwd.as_deref(), Some("/home/u/docs"));
        }
        // Escaping home refuses and never executes.
        fake.script(vec![json!({})]);
        fake.script(vec![
            json!({ "platform": "linux", "shell": "/bin/bash", "home": "/home/u" }),
        ]);
        let outcome = executor
            .execute(call(
                "user_computer_shell",
                json!({ "command": "pwd", "cwd": "../etc" }),
            ))
            .await
            .unwrap();
        let error = outcome.value["error"].as_str().unwrap_or("");
        assert!(
            error.contains("cwd must be inside the user's home folder"),
            "{error}"
        );
        assert_eq!(fake.execute_requests.lock().unwrap().len(), 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_screen_observe_and_act_shapes() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ucscreen").await;
        let fake = FakeDevices::new(
            vec![device("dev1", "darwin", true)],
            vec![connected_device("dev1", "darwin")],
        );
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, _ctx) =
            make_executor(&pool, &fx, "user", Mode::Never, &paired_scope(&fx), Some(gateway), None).await;
        fake.script(vec![json!({
            "app": "Notes", "title": "Notes", "tree": "[1] row",
            "image": { "data": "aGk=", "mimeType": "image/png", "width": 800, "height": 600 },
        })]);
        let outcome = executor
            .execute(call("user_computer_observe", json!({ "app": "Notes" })))
            .await
            .unwrap();
        let text = outcome.value.as_str().unwrap_or("");
        assert!(text.contains("observed"), "{text}");
        assert!(text.contains("[1] row"), "{text}");
        // Stored result (Y5): name and size only, no rows.
        // (Images ride ToolReply.images; the executor
        // callback does not forward them yet — seam.)
        let stored: Value = sqlx::query_scalar(
            r#"SELECT result FROM external_effects WHERE "runId" = $1 AND kind = 'user_computer_observe' ORDER BY "createdAt" DESC LIMIT 1"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored["width"], json!(800));
        assert_eq!(stored["height"], json!(600));
        assert!(stored.get("tree").is_none(), "{stored}");

        // 25 actions refuses at validation, before any request.
        let many: Vec<Value> = (0..25).map(|_| json!({ "kind": "wait", "ms": 1 })).collect();
        let error = executor
            .execute(call("user_computer_act", json!({ "app": "Notes", "actions": many })))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("actions") || error.to_string().contains("invalid"),
            "{error}"
        );

        fake.script(vec![json!({
            "completed": 1,
            "error": "element gone",
            "observation": { "app": "Notes", "tree": "[2] after" },
        })]);
        let outcome = executor
            .execute(call(
                "user_computer_act",
                json!({ "app": "Notes", "actions": [{ "kind": "click", "element": 1 }, { "kind": "wait", "ms": 5 }] }),
            ))
            .await
            .unwrap();
        let text = outcome.value.as_str().unwrap_or("");
        assert!(text.contains("completed 1 of 2 actions"), "{text}");
        assert!(text.contains("stopped: element gone"), "{text}");
        assert!(text.contains("[2] after"), "{text}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_owner_rules_refuse() {
    let _url = test_url();
    // Routine whose approval hash went stale: D3 refuses at prepare.
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ucowner1").await;
        let routine = format!("routine_{}", nonce());
        sqlx::query(
            r#"INSERT INTO routines (id, "spaceId", "botId", "userId", "threadId", name, prompt, crons, active, "inChat", "computerPromptHash", "nextRunAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, 'R', 'Check mail', ARRAY['0 9 * * *'], true, true, 'stale-hash', now(), now())"#,
        )
        .bind(&routine)
        .bind(&fx.space)
        .bind(&fx.bot)
        .bind(&fx.user)
        .bind(&fx.thread)
        .execute(&pool)
        .await
        .unwrap();
        let fake = FakeDevices::new(
            vec![device("dev1", "linux", true)],
            vec![connected_device("dev1", "linux")],
        );
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let uc = UcScope { routine: true, ..paired_scope(&fx) };
        let (executor, _ctx) =
            make_executor(&pool, &fx, "routine", Mode::Never, &uc, Some(gateway), Some(routine)).await;
        let error = executor
            .execute(call("user_computer_shell", json!({ "command": "pwd" })))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot use its owner's computer"), "{error}");
        assert!(fake.requests.lock().unwrap().is_empty());
    })
    .await;
    // A claimed steering message (the person just wrote) refuses too.
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ucowner2").await;
        let message_id = format!("msg_{}", nonce());
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks)
               VALUES ($1, $2, 9001, 'user', '[]'::jsonb)"#,
        )
        .bind(&message_id)
        .bind(&fx.thread)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO steering_messages (id, "messageId", "botId", "userId", "runId", "claimedAt", "createdAt")
               VALUES ($1, $2, $3, $4, $5, now(), now())"#,
        )
        .bind(format!("steer_{}", nonce()))
        .bind(&message_id)
        .bind(&fx.bot)
        .bind(&fx.user)
        .bind(&fx.run_id)
        .execute(&pool)
        .await
        .unwrap();
        let fake = FakeDevices::new(
            vec![device("dev1", "linux", true)],
            vec![connected_device("dev1", "linux")],
        );
        let gateway: Arc<dyn UserDeviceGateway> = fake.clone();
        let (executor, _ctx) =
            make_executor(&pool, &fx, "user", Mode::Never, &paired_scope(&fx), Some(gateway), None).await;
        let error = executor
            .execute(call("user_computer_shell", json!({ "command": "pwd" })))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot use its owner's computer"), "{error}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_uc_offline_calls_wait_only_for_paired_disconnected() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let _ = pool;
        let fake = FakeDevices::new(vec![device("dev1", "linux", false)], vec![]);
        let calls = vec![
            rakazo_worker::run_tools::owner_device::OfflineCall {
                id: "a".to_owned(),
                tool_name: "user_computer_shell".to_owned(),
                computer_id: Some("dev1".to_owned()),
                target_invalid: false,
            },
            rakazo_worker::run_tools::owner_device::OfflineCall {
                id: "b".to_owned(),
                tool_name: "user_computer_shell".to_owned(),
                computer_id: None,
                target_invalid: false,
            },
            rakazo_worker::run_tools::owner_device::OfflineCall {
                id: "c".to_owned(),
                tool_name: "user_computer_shell".to_owned(),
                computer_id: Some("ghost".to_owned()),
                target_invalid: false,
            },
            rakazo_worker::run_tools::owner_device::OfflineCall {
                id: "d".to_owned(),
                tool_name: "user_computer_shell".to_owned(),
                computer_id: Some("dev1".to_owned()),
                target_invalid: true,
            },
        ];
        let waiting =
            rakazo_worker::run_tools::owner_device::offline_calls(fake.as_ref(), "user-x", &calls)
                .await;
        assert_eq!(waiting, HashSet::from(["a".to_owned(), "b".to_owned()]));
    })
    .await;
}
