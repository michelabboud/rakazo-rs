//! TOOL-19 page browser tools over PostgreSQL
//! with a scripted page browser (the stub
//! provider stands in for the supervisor's live
//! browser, which owns the frame-origin check
//! itself): refused addresses, snapshot shaping,
//! stale refs, saved-value fills and their
//! secrecy, uploads, downloads, the purchase
//! count and claim order, person control, a lost
//! session, a mid-act death, and the missing
//! resolver. All `#[ignore]`d: run with
//! `TEST_DATABASE_URL` set and
//! `--ignored --test-threads=1`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::computers::{PageBrowserResult, SandboxError};
use rakazo_adapters::page_browser::CardField;
use rakazo_adapters::types::AbortSignal;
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
use rakazo_worker::run_tools::browser::act::browser_act;
use rakazo_worker::run_tools::browser::fill::{
    Fill, FillCall, FillGuard, FillReference, FillRefusal, FillValues,
};
use rakazo_worker::run_tools::browser::navigate::browser_navigate;
use rakazo_worker::run_tools::browser::snapshot::browser_snapshot;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::RunToolExecutor;
use rakazo_worker::run_tools::gate::decide::PersonGate;
use rakazo_worker::run_tools::occurrence::{Occurrences, effect_key};
use rakazo_worker::run_tools::register_areas;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{ToolCall, ToolError, ToolReply};
use rakazo_worker::run_tools::screen::PaymentCheck;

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
    bot1: String,
    thread1: String,
    team: String,
    task: String,
    run_id: String,
    attempt_id: String,
    home_root: PathBuf,
    artifacts_root: PathBuf,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot1: format!("bot_{tag}_{run}"),
        thread1: format!("thread_{tag}_{run}"),
        team: format!("computer_team_{tag}_{run}"),
        task: format!("task_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
        attempt_id: format!("attempt_{tag}_{run}"),
        home_root: std::env::temp_dir().join(format!("rakazo-bw-home-{tag}-{run}")),
        artifacts_root: std::env::temp_dir().join(format!("rakazo-bw-art-{tag}-{run}")),
    };
    let team_home = format!("team-{}", fx.space);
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
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, state,
           "homeRevision", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'team', $4, $4, 'docker', 'stopped', 'rev1', now(), now())"#,
    )
    .bind(&fx.team).bind(&fx.space).bind(&fx.user).bind(&team_home)
    .execute(pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "computerId", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'B', 'blue', 'shared', $4, now(), now())"#,
    )
    .bind(&fx.bot1).bind(&fx.space).bind(&fx.user).bind(&fx.team)
    .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread1).bind(&fx.space).bind(&fx.user).bind(&fx.bot1).execute(pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#,
    )
    .bind(&fx.task).bind(&fx.space).bind(&fx.bot1).bind(&fx.thread1).bind(&fx.user)
    .execute(pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "leaseExpiresAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now() + interval '1 hour', now(), now())"#,
    )
    .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot1).bind(&fx.thread1).bind(&fx.task).bind(&fx.user)
    .execute(pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), 'user')"#,
    )
    .bind(&fx.run_id).bind(&fx.bot1).bind(&fx.thread1).bind(&fx.task).bind(&fx.space).bind(&fx.user)
    .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&fx.attempt_id).bind(&fx.run_id).execute(pool).await.unwrap();
    fx
}

#[derive(Clone)]
struct Knobs {
    page_browser: bool,
    graphical: bool,
}

fn knobs() -> Knobs {
    Knobs {
        page_browser: true,
        graphical: true,
    }
}

fn scope(fx: &Fx, knobs: &Knobs) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: fx.run_id.clone(),
            task_id: Some(fx.task.clone()),
            attempt_id: Some(fx.attempt_id.clone()),
            space_id: fx.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: fx.bot1.clone(),
            bot_name: "B".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: fx.user.clone(),
            thread_id: fx.thread1.clone(),
            group_id: None,
            private_member_id: None,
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
        computer_off: false,
        model_sees_images: false,
        graphical_tools_allowed: knobs.graphical,
        in_computer_mode: false,
        page_browser_allowed: knobs.page_browser,
        team_chat_broadcast: false,
        team_chat_links: false,
        team_chat_delete: false,
        email_inbox: false, email_send: false, email_claim: false,
    }
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    knobs: &Knobs,
    stub: Arc<StubProvider>,
    fills: Option<Arc<dyn FillValues>>,
    payment: Option<Arc<dyn PaymentCheck>>,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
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
    deps.fill_values = fills;
    if let Some(payment) = payment {
        deps.payment_gate = payment;
    }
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

fn script(stub: &StubProvider, payload: Value) {
    stub.page_browser_script
        .lock()
        .unwrap()
        .push_back(Ok(PageBrowserResult { payload }));
}

fn script_err(stub: &StubProvider, message: &str) {
    stub.page_browser_script
        .lock()
        .unwrap()
        .push_back(Err(SandboxError::Other(message.to_owned())));
}

fn browser_calls(stub: &StubProvider) -> Vec<(String, Value)> {
    stub.page_browser_calls
        .lock()
        .unwrap()
        .iter()
        .map(|command| (command.action.clone(), command.payload.clone()))
        .collect()
}

/// One fill call as the resolver saw it.
#[derive(Clone, Debug)]
struct FillSeen {
    kind: &'static str,
    page_url: Option<String>,
    index: usize,
}

#[derive(Default)]
struct GuardInner {
    typed: Mutex<usize>,
    claims: Mutex<usize>,
    restores: Mutex<usize>,
    refusal: Option<String>,
    error: Option<String>,
}

struct Guard(Arc<GuardInner>);

#[async_trait::async_trait]
impl FillGuard for Guard {
    async fn claim(&self) -> Result<Option<String>, ToolError> {
        *self.0.claims.lock().unwrap() += 1;
        if let Some(error) = &self.0.error {
            return Err(ToolError::Failed(error.clone()));
        }
        Ok(self.0.refusal.clone())
    }
    async fn restore(&self) -> Result<(), ToolError> {
        *self.0.restores.lock().unwrap() += 1;
        Ok(())
    }
    async fn typed(&self) {
        *self.0.typed.lock().unwrap() += 1;
    }
}

/// A fake saved-value resolver: hands back one
/// text on one origin, hiding it in the run
/// first, as the contract duties require.
struct FakeFills {
    seen: Arc<Mutex<Vec<FillSeen>>>,
    guards: Arc<Mutex<Vec<Arc<GuardInner>>>>,
    text: String,
    origin: String,
    sites: Vec<String>,
    hidden: bool,
    claim_refusal: Option<String>,
    claim_error: Option<String>,
    unreadable: bool,
    claim_none: bool,
}

impl FakeFills {
    fn new(text: &str, origin: &str) -> Self {
        Self {
            seen: Arc::new(Mutex::new(Vec::new())),
            guards: Arc::new(Mutex::new(Vec::new())),
            text: text.to_owned(),
            origin: origin.to_owned(),
            sites: vec![origin.to_owned()],
            hidden: true,
            claim_refusal: None,
            claim_error: None,
            unreadable: false,
            claim_none: false,
        }
    }
}

#[async_trait::async_trait]
impl FillValues for FakeFills {
    fn claims(&self, _reference: &FillReference) -> bool {
        !self.claim_none
    }

    async fn resolve(
        &self,
        cx: &RunToolContext,
        reference: &FillReference,
        call: &FillCall<'_>,
    ) -> Result<Fill, FillRefusal> {
        let kind = match reference {
            FillReference::Login { .. } => "login",
            FillReference::LoginCode { .. } => "login_code",
            FillReference::GivenCode => "given_code",
            FillReference::Card { .. } => "card",
            FillReference::PurchaseCard { .. } => "purchase_card",
            FillReference::PayToken { .. } => "pay_token",
        };
        self.seen.lock().unwrap().push(FillSeen {
            kind,
            page_url: call.page_url.map(str::to_owned),
            index: call.index,
        });
        if self.unreadable {
            return Err(FillRefusal::Unreadable);
        }
        cx.add_secrets([self.text.clone()]);
        let guard = Arc::new(GuardInner {
            refusal: self.claim_refusal.clone(),
            error: self.claim_error.clone(),
            ..Default::default()
        });
        self.guards.lock().unwrap().push(guard.clone());
        let merchant_account_id =
            matches!(reference, FillReference::PayToken { .. }).then(|| "acct_fake".to_owned());
        Ok(Fill {
            text: self.text.clone(),
            origin: self.origin.clone(),
            hidden: self.hidden,
            sites: self.sites.clone(),
            merchant_account_id,
            guard: Some(Box::new(Guard(guard))),
        })
    }
}

#[derive(Default)]
struct PaymentRec {
    counts: Mutex<usize>,
    releases: Mutex<usize>,
    refusal: Option<String>,
}

#[async_trait::async_trait]
impl PaymentCheck for PaymentRec {
    async fn count_payment(&self, _ctx: &RunToolContext, _call: &ToolCall) -> Option<String> {
        *self.counts.lock().unwrap() += 1;
        self.refusal.clone()
    }

    async fn release_payment(&self, _ctx: &RunToolContext, _call: &ToolCall) {
        *self.releases.lock().unwrap() += 1;
    }
}

/// The reply as the model reads it, parsed: a
/// sized page reply is text (the elements stay
/// in the stored details).
fn shown(reply: &ToolReply) -> Value {
    match &reply.value {
        Value::String(text) => serde_json::from_str(text).unwrap_or_else(|_| reply.value.clone()),
        other => other.clone(),
    }
}

fn page_ok(url: &str, tree: &str) -> Value {
    json!({
        "ok": true,
        "url": url,
        "title": "Page",
        "tree": tree,
        "elements": [{ "ref": "e1", "role": "textbox", "name": "Email" }],
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn offering_follows_page_browser_allowed() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "offer").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), None, None).await;
        for name in ["browser_navigate", "browser_snapshot", "browser_act"] {
            assert!(ctx.is_offered(name), "{name} should be offered");
        }
        let mut off = knobs();
        off.page_browser = false;
        let (_e2, ctx2) = make_executor(&pool, &fx, &off, stub, None, None).await;
        for name in ["browser_navigate", "browser_snapshot", "browser_act"] {
            assert!(!ctx2.is_offered(name), "{name} should be hidden");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn refused_addresses_touch_nothing() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "addr").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), None, None).await;
        for url in [
            "file:///etc/passwd",
            "ftp://example.test/file",
            "http://user:secret@example.test/",
            "https://user@example.test/",
            "example.test/no-scheme",
            "",
        ] {
            let reply =
                browser_navigate(ctx.clone(), call("browser_navigate", json!({ "url": url })))
                    .await
                    .unwrap();
            assert_eq!(reply.value["ok"], false, "{url}");
            assert_eq!(reply.value["uncertain"], false, "{url}");
            assert_eq!(
                reply.value["error"], "An HTTP(S) URL without embedded credentials is required",
                "{url}"
            );
        }
        assert!(
            browser_calls(&stub).is_empty(),
            "a refused address reached the browser"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn snapshot_cut_query_and_oversize() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "snap").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), None, None).await;
        // A sized page: the model text drops `elements`, the
        // stored details keep them.
        script(
            &stub,
            page_ok("https://example.test/", "- textbox \"Email\" [e1]"),
        );
        let reply = browser_snapshot(
            ctx.clone(),
            call(
                "browser_snapshot",
                json!({ "query": "  ".to_string() + &"q".repeat(250) }),
            ),
        )
        .await
        .unwrap();
        let text = reply.value.as_str().expect("sized reply is text");
        assert!(text.contains("\"tree\""), "{text}");
        assert!(
            !text.contains("\"elements\""),
            "elements leaked into the text: {text}"
        );
        let stored = reply.stored.clone().expect("details kept");
        assert_eq!(stored["elements"][0]["ref"], "e1");
        let sent = browser_calls(&stub);
        assert_eq!(sent[0].0, "snapshot");
        assert_eq!(sent[0].1["query"].as_str().unwrap().len(), 200);
        // An oversized page goes as it is, elements included.
        script(&stub, page_ok("https://example.test/", &"x".repeat(13_000)));
        let reply = browser_snapshot(ctx.clone(), call("browser_snapshot", json!({})))
            .await
            .unwrap();
        assert!(reply.value.is_object(), "oversized reply stays an object");
        assert!(reply.value["elements"].is_array());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn stale_ref_is_settled_and_types_nothing() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "stale").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let fills = Arc::new(FakeFills::new("s3cret-value", "https://example.test"));
        let (_e, ctx) = make_executor(
            &pool,
            &fx,
            &knobs(),
            stub.clone(),
            Some(fills.clone()),
            None,
        )
        .await;
        script(
            &stub,
            json!({
                "ok": false,
                "uncertain": false,
                "completed": 0,
                "url": "https://example.test/login",
                "title": "Sign in",
                "tree": "- textbox \"Password\" [e7]",
                "elements": [{ "ref": "e7", "role": "textbox", "name": "Password" }],
                "error": "Stale element ref \"e1\": the page has changed since that snapshot. Use a ref from the page below.",
            }),
        );
        let reply = browser_act(
            ctx,
            call(
                "browser_act",
                json!({ "actions": [
                    { "kind": "fill_secret", "ref": "e1", "secret": "Mail", "field": "Password" }
                ] }),
            ),
        )
        .await
        .unwrap();
        let shown = shown(&reply);
        assert_eq!(shown["ok"], false);
        assert_eq!(shown["uncertain"], false);
        assert!(shown["error"].as_str().unwrap().contains("Stale element ref"));
        {
            let guards = fills.guards.lock().unwrap();
            assert_eq!(guards.len(), 1);
            assert_eq!(*guards[0].typed.lock().unwrap(), 0, "an unreached fill was marked typed");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn fill_carries_its_origin_and_the_seen_page() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "origin").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let fills = Arc::new(FakeFills::new("s3cret-value", "https://example.test"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), Some(fills.clone()), None).await;
        // The run sees the login page first: the resolver is
        // told the page as last reported.
        script(&stub, page_ok("https://example.test/login", "- textbox \"Password\" [e1]"));
        browser_navigate(ctx.clone(), call("browser_navigate", json!({ "url": "https://example.test/login" }))).await.unwrap();
        // The browser itself refuses off-origin fills (the
        // supervisor's frame check); the worker carries the
        // origin and surfaces the refusal settled.
        script(&stub, json!({
            "ok": false, "uncertain": false, "completed": 0,
            "url": "https://other.example/login", "title": "Sign in",
            "tree": "- textbox \"Password\" [e1]",
            "elements": [{ "ref": "e1", "role": "textbox", "name": "Password" }],
            "error": "This login is saved for https://example.test; the page is on https://other.example. Open the saved site with browser_navigate, then fill again.",
        }));
        let reply = browser_act(ctx, call("browser_act", json!({ "actions": [
            { "kind": "fill_secret", "ref": "e1", "secret": "Mail", "field": "Password" }
        ] }))).await.unwrap();
        assert!(shown(&reply)["error"].as_str().unwrap().contains("saved for https://example.test"));
        let seen = fills.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].kind, "login");
        assert_eq!(seen[0].page_url.as_deref(), Some("https://example.test/login"));
        assert_eq!(seen[0].index, 0);
        drop(seen);
        let sent = browser_calls(&stub);
        let act_step = &sent[1].1["actions"][0];
        assert_eq!(act_step["kind"], "fill");
        assert_eq!(act_step["field"], "password");
        assert_eq!(act_step["origin"], "https://example.test");
        assert_eq!(act_step["text"], "s3cret-value", "the browser receives the value with its origin");
    }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn moved_site_note_after_settled_refusal() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "moved").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let mut fills = FakeFills::new("s3cret-value", "https://a.example");
        fills.sites = vec!["https://a.example".to_owned(), "https://b.example".to_owned()];
        let fills = Arc::new(fills);
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), Some(fills), None).await;
        script(&stub, page_ok("https://a.example/login", "- textbox \"Password\" [e1]"));
        browser_navigate(ctx.clone(), call("browser_navigate", json!({ "url": "https://a.example/login" }))).await.unwrap();
        script(&stub, json!({
            "ok": false, "uncertain": false, "completed": 0,
            "url": "https://b.example/login", "title": "Sign in",
            "tree": "- textbox \"Password\" [e1]",
            "elements": [{ "ref": "e1", "role": "textbox", "name": "Password" }],
            "error": "This login is saved for https://a.example; the page is on https://b.example. Open the saved site with browser_navigate, then fill again.",
        }));
        let reply = browser_act(ctx, call("browser_act", json!({ "actions": [
            { "kind": "fill_secret", "ref": "e1", "secret": "Mail", "field": "Password" }
        ] }))).await.unwrap();
        assert_eq!(
            shown(&reply)["note"],
            "The page moved to another of this login's sites. Call browser_act again to fill it there."
        );
    }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn page_echo_is_hidden_in_both_forms() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "echo").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let secret = "p@ss\"word\\1";
        let fills = Arc::new(FakeFills::new(secret, "https://example.test"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), Some(fills), None).await;
        // The page echoes the username-shaped value raw in an
        // element value and JSON-escaped inside the tree line.
        let escaped = json!(secret).to_string().trim_matches('"').to_owned();
        script(&stub, json!({
            "ok": true, "completed": 1,
            "url": "https://example.test/home", "title": "Home",
            "tree": format!("- textbox \"Password\" [e1] value=\"{escaped}\""),
            "elements": [{ "ref": "e1", "role": "textbox", "name": "Password", "value": secret }],
        }));
        let reply = browser_act(ctx, call("browser_act", json!({ "actions": [
            { "kind": "fill_secret", "ref": "e1", "secret": "Mail", "field": "Password" }
        ] }))).await.unwrap();
        let shown = match &reply.value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        assert!(!shown.contains(secret), "raw secret in the reply: {shown}");
        assert!(!shown.contains(&escaped), "escaped secret in the reply: {shown}");
        assert!(shown.contains("[e1]"), "page text lost: {shown}");
        let stored = reply.stored.clone().expect("details kept");
        assert_eq!(stored["elements"][0]["value"], "[redacted]", "stored value is scrubbed too");
    }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn filled_value_never_reaches_stored_rows() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "leak").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let secret = "dont-store-this-value";
        let fills = Arc::new(FakeFills::new(secret, "https://example.test"));
        let (executor, ctx) =
            make_executor(&pool, &fx, &knobs(), stub.clone(), Some(fills), None).await;
        script(
            &stub,
            json!({
                "ok": true, "completed": 1,
                "url": "https://example.test/home", "title": "Home",
                "tree": format!("- textbox \"Name\" [e1] value=\"{secret}\""),
                "elements": [{ "ref": "e1", "role": "textbox", "name": "Name", "value": secret }],
            }),
        );
        let out = executor
            .execute(call(
                "browser_act",
                json!({ "actions": [
            { "kind": "fill_secret", "ref": "e1", "secret": "Mail", "field": "Password" }
        ] }),
            ))
            .await
            .unwrap();
        let shown = out.value.to_string();
        assert!(!shown.contains(secret), "secret in the reply: {shown}");
        assert!(
            ctx.secret_values().contains(&secret.to_owned()),
            "the run hides it in memory"
        );
        // The stored effect (request and result) and the run
        // mirror carry no trace of the value.
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            r#"SELECT request::text, result::text FROM external_effects WHERE "runId" = $1"#,
        )
        .bind(&fx.run_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(!rows.is_empty(), "the executor stored the effect");
        for (request, result) in &rows {
            assert!(
                !request.contains(secret),
                "secret in stored request: {request}"
            );
            assert!(
                !result.as_deref().unwrap_or("").contains(secret),
                "secret in stored result"
            );
        }
        let events: String = sqlx::query_scalar(
            r#"SELECT COALESCE(events::text, '') FROM rakazo_runs WHERE run_id = $1"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!events.contains(secret), "secret in run events: {events}");
        // The browser wire did carry it, with its origin:
        // that is the one place the value may be.
        let sent = browser_calls(&stub);
        assert!(sent[0].1.to_string().contains(secret));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn upload_outside_the_roots_is_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "upload").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), None, None).await;
        let reply = browser_act(
            ctx.clone(),
            call(
                "browser_act",
                json!({ "actions": [
            { "kind": "upload", "ref": "e3", "paths": ["../escape.txt"] }
        ] }),
            ),
        )
        .await
        .unwrap();
        assert_eq!(reply.value["ok"], false);
        assert_eq!(reply.value["uncertain"], false);
        assert!(
            reply.value["error"].as_str().unwrap().contains("escapes"),
            "{}",
            reply.value
        );
        assert_eq!(reply.value["completed"], 0);
        assert!(
            browser_calls(&stub).is_empty(),
            "a refused upload reached the browser"
        );
        // Inside the roots: paths resolve to the bot folder
        // and the shared folder, with both roots named.
        script(
            &stub,
            json!({
                "ok": true, "completed": 1,
                "url": "https://example.test/", "title": "Up",
                "tree": "- button \"Send\" [e1]", "elements": [],
            }),
        );
        browser_act(
            ctx,
            call(
                "browser_act",
                json!({ "actions": [
            { "kind": "upload", "ref": "e3", "paths": ["notes/a.txt", "shared/b.txt"] }
        ] }),
            ),
        )
        .await
        .unwrap();
        let sent = browser_calls(&stub);
        let step = &sent[0].1["actions"][0];
        assert_eq!(step["paths"][0], format!("bots/{}/notes/a.txt", fx.bot1));
        assert_eq!(step["paths"][1], "shared/b.txt");
        assert_eq!(step["roots"][0], format!("bots/{}", fx.bot1));
        assert_eq!(step["roots"][1], "shared");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn download_is_named_by_its_bot_path() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "dl").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), None, None).await;
        script(&stub, json!({
            "ok": true,
            "url": "https://example.test/", "title": "Files",
            "tree": "- link \"Report\" [e1]",
            "elements": [{ "ref": "e1", "role": "link", "name": "Report" }],
            "downloads": [{ "path": format!("bots/{}/Downloads/report.pdf", fx.bot1), "name": "report.pdf" }],
        }));
        let reply = browser_snapshot(ctx, call("browser_snapshot", json!({}))).await.unwrap();
        let shown: Value = match &reply.value {
            Value::String(text) => serde_json::from_str(text).unwrap(),
            other => other.clone(),
        };
        assert_eq!(shown["downloads"][0]["path"], "Downloads/report.pdf");
        assert_eq!(shown["downloads"][0]["name"], "report.pdf");
        // The helper was told the bot's Downloads folder.
        let sent = browser_calls(&stub);
        assert_eq!(sent[0].1["downloads"], format!("bots/{}/Downloads", fx.bot1));
    }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn payment_counted_claim_released_on_refusals() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        // A refused code claim: the purchase is released and
        // the page is never asked.
        let fx = seed(&pool, "pay1").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let mut fills = FakeFills::new("482916", "https://shop.example");
        fills.claim_refusal = Some("That code was already used.".to_owned());
        let fills = Arc::new(fills);
        let payment = Arc::new(PaymentRec::default());
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), Some(fills.clone()), Some(payment.clone())).await;
        let reply = browser_act(ctx, call("browser_act", json!({
            "purchaseApproval": { "steps": [1], "site": "shop.example", "label": "Pay now", "amount": "3.00", "total": "3.50" },
            "actions": [
                { "kind": "fill_code", "ref": "e2" },
                { "kind": "click", "ref": "e1" }
            ]
        }))).await.unwrap();
        assert_eq!(shown(&reply)["error"], "That code was already used.");
        assert_eq!(shown(&reply)["completed"], 0);
        assert_eq!(*payment.counts.lock().unwrap(), 1);
        assert_eq!(*payment.releases.lock().unwrap(), 1, "a refused claim releases the purchase");
        assert!(browser_calls(&stub).is_empty(), "the page was asked after a refused claim");
        {
            let guards = fills.guards.lock().unwrap();
            assert_eq!(*guards[0].claims.lock().unwrap(), 1);
            assert_eq!(*guards[0].typed.lock().unwrap(), 0);
            assert_eq!(*guards[0].restores.lock().unwrap(), 0);
        }
        // The page refuses the approved click before it
        // happens: stamped wire, purchase released, code back.
        let fx2 = seed(&pool, "pay2").await;
        let stub2 = Arc::new(StubProvider::new("fake"));
        let fills2 = Arc::new(FakeFills::new("482916", "https://shop.example"));
        let payment2 = Arc::new(PaymentRec::default());
        let (_e2, ctx2) = make_executor(&pool, &fx2, &knobs(), stub2.clone(), Some(fills2.clone()), Some(payment2.clone())).await;
        script(&stub2, json!({
            "ok": false, "uncertain": false, "completed": 0,
            "url": "https://shop.example/cart", "title": "Cart",
            "tree": "- button \"Pay now\" [e1]", "elements": [{ "ref": "e1", "role": "button", "name": "Pay now" }],
            "error": "The page is not on the merchant's site for this purchase. Open the merchant's checkout with browser_navigate, then fill again.",
        }));
        let reply = browser_act(ctx2, call("browser_act", json!({
            "purchaseApproval": { "steps": [1], "site": "shop.example", "label": "Pay now", "amount": "3.00", "total": "3.50" },
            "actions": [
                { "kind": "fill_code", "ref": "e2" },
                { "kind": "click", "ref": "e1" }
            ]
        }))).await.unwrap();
        assert_eq!(shown(&reply)["completed"], 0);
        assert_eq!(*payment2.counts.lock().unwrap(), 1);
        assert_eq!(*payment2.releases.lock().unwrap(), 1, "an unpressed purchase is released");
        let sent = browser_calls(&stub2);
        let click = &sent[0].1["actions"][1];
        assert_eq!(click["approved"], true);
        assert_eq!(click["site"], "shop.example");
        assert_eq!(click["amount"], "3.00");
        assert_eq!(click["total"], "3.50");
        {
            let guards2 = fills2.guards.lock().unwrap();
            assert_eq!(*guards2[0].typed.lock().unwrap(), 0);
            assert_eq!(*guards2[0].restores.lock().unwrap(), 1, "a clearly refused code goes back");
        }
    }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn person_handed_back_blocks_the_batch() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "person").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), None, None).await;
        // A person used the screen since the bot last read
        // its fence (4 then, 5 now): the batch is not run.
        sqlx::query(r#"UPDATE computers SET "controlFence" = 5 WHERE id = $1"#)
            .bind(&fx.team).execute(&pool).await.unwrap();
        ctx.screen.lock().unwrap().control_fence = Some(4);
        let reply = browser_act(ctx.clone(), call("browser_act", json!({ "actions": [
            { "kind": "click", "ref": "e1" }
        ] }))).await.unwrap();
        assert!(reply.value["error"].as_str().unwrap().contains("handed it back"), "{}", reply.value);
        assert!(browser_calls(&stub).is_empty(), "the batch ran after a hand-back");
        // A batch stopped partway reports the steps done.
        let fx2 = seed(&pool, "partial").await;
        let stub2 = Arc::new(StubProvider::new("fake"));
        let (_e2, ctx2) = make_executor(&pool, &fx2, &knobs(), stub2.clone(), None, None).await;
        script(&stub2, json!({
            "ok": false, "uncertain": false, "completed": 1,
            "url": "https://example.test/", "title": "P",
            "tree": "- button \"Two\" [e2]", "elements": [{ "ref": "e2", "role": "button", "name": "Two" }],
            "error": "The person took control of the screen.",
        }));
        let reply = browser_act(ctx2, call("browser_act", json!({ "actions": [
            { "kind": "click", "ref": "e1" },
            { "kind": "click", "ref": "e2" }
        ] }))).await.unwrap();
        assert_eq!(shown(&reply)["completed"], 1);
    }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn lost_session_is_uncertain_and_counts_typed() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lost").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), None, None).await;
        script_err(&stub, "connection refused");
        let reply = browser_navigate(
            ctx.clone(),
            call(
                "browser_navigate",
                json!({ "url": "https://example.test/" }),
            ),
        )
        .await
        .unwrap();
        assert!(
            reply.value["error"]
                .as_str()
                .unwrap()
                .contains("connection refused"),
            "{}",
            reply.value
        );
        assert_eq!(reply.value["fallback"], "computer_act");
        assert!(
            reply.value["note"]
                .as_str()
                .unwrap()
                .contains("could not complete this step")
        );
        // Act with no answer: uncertain, and the code the
        // page may have typed is spent, never restored.
        let fx2 = seed(&pool, "lost2").await;
        let stub2 = Arc::new(StubProvider::new("fake"));
        let fills = Arc::new(FakeFills::new("482916", "https://example.test"));
        let (_e2, ctx2) = make_executor(
            &pool,
            &fx2,
            &knobs(),
            stub2.clone(),
            Some(fills.clone()),
            None,
        )
        .await;
        script_err(&stub2, "browser gone");
        let reply = browser_act(
            ctx2,
            call(
                "browser_act",
                json!({ "actions": [
            { "kind": "fill_code", "ref": "e2" }
        ] }),
            ),
        )
        .await
        .unwrap();
        assert_eq!(reply.value["ok"], false);
        assert_eq!(reply.value["uncertain"], true);
        assert!(
            reply.value["error"]
                .as_str()
                .unwrap()
                .contains("browser gone"),
            "{}",
            reply.value
        );
        {
            let guards = fills.guards.lock().unwrap();
            assert_eq!(*guards[0].claims.lock().unwrap(), 1);
            assert_eq!(*guards[0].typed.lock().unwrap(), 1);
            assert_eq!(*guards[0].restores.lock().unwrap(), 0);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn worker_killed_mid_act_settles_uncertain() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "died").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let args = json!({ "actions": [{ "kind": "click", "ref": "e1" }] });
        let (_digest, base) = effect_key(&fx.run_id, "browser_act", &args).unwrap();
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "updatedAt")
               VALUES ('effect_stale_browser', $1, $2, 'browser_act', $3, 'executing', $4::jsonb, NULL, now())"#,
        )
        .bind(&fx.space).bind(&fx.run_id).bind(&base).bind(args.to_string())
        .execute(&pool).await.unwrap();
        let (executor, _ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), None, None).await;
        let out = executor.execute(call("browser_act", args.clone())).await.unwrap();
        assert_eq!(out.value["uncertain"], true, "{}", out.value);
        assert!(
            browser_calls(&stub).iter().all(|(action, _)| action != "act"),
            "the batch ran on a settled-uncertain call"
        );
        let status: String = sqlx::query_scalar(r#"SELECT status FROM external_effects WHERE "idempotencyKey" = $1"#)
            .bind(&base).fetch_one(&pool).await.unwrap();
        assert_eq!(status, "uncertain");
    }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn missing_resolver_answers_unavailable() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "nores").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(), stub.clone(), None, None).await;
        let cases: Vec<(Value, &str)> = vec![
            (json!({ "actions": [{ "kind": "fill_secret", "ref": "e1", "secret": "Mail", "field": "Password" }] }), "Saved logins are unavailable here."),
            (json!({ "actions": [{ "kind": "fill_card", "purchase": "pur_1", "field": "number" }] }), "Card fills are unavailable here."),
            (json!({ "actions": [{ "kind": "fill_code", "ref": "e1" }] }), "Codes are unavailable here."),
            (json!({ "actions": [{ "kind": "fill_pay_token", "purchase": "pur_1" }] }), "Pay tokens are unavailable here."),
        ];
        for (args, expected) in cases {
            let label = args.to_string();
            let reply = browser_act(ctx.clone(), call("browser_act", args)).await.unwrap();
            assert_eq!(reply.value["error"], expected, "{label}");
            assert_eq!(reply.value["completed"], 0);
        }
        assert!(browser_calls(&stub).is_empty());
        // A resolver that claims nothing reads the same.
        let fx2 = seed(&pool, "nores2").await;
        let stub2 = Arc::new(StubProvider::new("fake"));
        let mut fills = FakeFills::new("s3cret-value", "https://example.test");
        fills.claim_none = true;
        let (_e2, ctx2) = make_executor(&pool, &fx2, &knobs(), stub2.clone(), Some(Arc::new(fills)), None).await;
        let reply = browser_act(ctx2.clone(), call("browser_act", json!({ "actions": [
            { "kind": "fill_secret", "ref": "e1", "secret": "Mail", "field": "Password" }
        ] }))).await.unwrap();
        assert_eq!(reply.value["error"], "Saved logins are unavailable here.");
        // A resolver that cannot load answers without its
        // own words.
        let fx3 = seed(&pool, "nores3").await;
        let stub3 = Arc::new(StubProvider::new("fake"));
        let mut fills3 = FakeFills::new("s3cret-value", "https://example.test");
        fills3.unreadable = true;
        let (_e3, ctx3) = make_executor(&pool, &fx3, &knobs(), stub3, Some(Arc::new(fills3)), None).await;
        let reply = browser_act(ctx3, call("browser_act", json!({ "actions": [
            { "kind": "fill_card", "card": "Visa", "site": "https://shop.example", "field": "cvc" }
        ] }))).await.unwrap();
        assert_eq!(reply.value["error"], "This card could not be loaded.");
        let _ = CardField::Cvc;
    }).await;
}
