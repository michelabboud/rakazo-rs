#![allow(dead_code, clippy::too_many_arguments)]

//! TOOL-26 gated PG acceptance: a person's own
//! T3 Code environments through the run tools and
//! the poll job. Ported from TS
//! `t3code-connections.test.ts` (broker fake became
//! the Postgres seam over stored grants) and the
//! T3 section of `cloud-agent.postgres.test.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_adapters::cloud_agents::mcp_transport::{McpCallError, McpTransport};
use rakazo_adapters::cloud_agents::{
    CloudAgentActor, CloudAgentError, CloudCallContext, RejectReason,
    UserCloudAgents,
};
use rakazo_adapters::types::AbortSignal;
use rakazo_db::queue::PgJobQueue;
use rakazo_db::secrets::{PutOptions, SecretStore};
use rakazo_worker::cloud_agent_connections::PgUserCloudAgents;
use rakazo_worker::cloud_agent_poll::{CloudAgentPollDeps, poll_cloud_agent};
use rakazo_worker::run_tools::cloud_agents;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{ToolCall, ToolError};

#[path = "../../api/src/pg_test_schema.rs"]
mod pg_test_schema;

const TOKEN: &str = "fake-t3-token";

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
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

/// An in-process fake of the T3 Code MCP endpoint
/// behind the transport trait.
#[derive(Debug, Default)]
struct FakeT3 {
    expected_token: String,
    tools_by_endpoint: HashMap<String, Vec<Value>>,
    threads: HashMap<String, FakeThread>,
    launches: HashMap<String, String>,
    calls: Vec<(String, String, Value)>,
    last_token: Option<String>,
}

#[derive(Clone, Debug)]
struct FakeThread {
    title: String,
    runs: Vec<(String, String)>,
    branch: Option<String>,
    pr_url: Option<String>,
}

fn protocol_tools_json(empty: bool) -> Vec<Value> {
    if empty {
        return Vec::new();
    }
    let object = |properties: Value| json!({ "type": "object", "properties": properties });
    let string = json!({ "type": "string" });
    vec![
        json!({ "name": "t3_project_list", "inputSchema": object(json!({
            "cursor": { "type": "integer" }, "limit": { "type": "integer" },
        })) }),
        json!({ "name": "t3_thread_launch", "inputSchema": json!({
            "type": "object",
            "properties": {
                "title": string, "message": string, "clientRequestId": string,
                "scratch": { "type": "boolean" }, "projectId": string,
                "workspaceStrategy": { "type": "object", "properties": {
                    "type": string, "baseRef": string,
                } },
                "modelSelection": { "type": "object", "properties": {
                    "instanceId": string, "model": string,
                } },
            },
            "required": ["title"],
        }) }),
        json!({ "name": "t3_thread_read", "inputSchema": json!({
            "type": "object",
            "properties": {
                "threadId": string,
                "limit": { "type": "integer" }, "runLimit": { "type": "integer" },
            },
            "required": ["threadId"],
        }) }),
        json!({ "name": "t3_thread_send", "inputSchema": json!({
            "type": "object",
            "properties": {
                "threadId": string, "message": string,
                "mode": { "type": "string", "enum": ["queue"] },
            },
            "required": ["threadId", "message"],
        }) }),
        json!({ "name": "t3_thread_interrupt", "inputSchema": json!({
            "type": "object",
            "properties": { "threadId": string, "runId": string },
            "required": ["threadId"],
        }) }),
        json!({ "name": "t3_queue", "inputSchema": json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["cancel"] },
                "threadId": string, "queuedRunId": string,
            },
            "required": ["action"],
        }) }),
        json!({ "name": "orchestrator_capabilities", "inputSchema": object(json!({})) }),
    ]
}

impl FakeT3 {
    fn new() -> Self {
        Self {
            expected_token: TOKEN.to_owned(),
            ..Self::default()
        }
    }

    fn check_token(&mut self, token: Option<&str>) -> Result<(), McpCallError> {
        self.last_token = token.map(str::to_owned);
        if token == Some(self.expected_token.as_str()) {
            Ok(())
        } else {
            Err(McpCallError::Http { code: 401, retry_after: None })
        }
    }

    fn complete(&mut self, thread_id: &str) {
        if let Some(thread) = self.threads.get_mut(thread_id) {
            for run in thread.runs.iter_mut() {
                if run.1 == "preparing" || run.1 == "starting" || run.1 == "running" {
                    run.1 = "completed".to_owned();
                }
            }
            thread.branch = Some("emulator/task".to_owned());
            if thread.title.to_lowercase().contains("pull request") {
                thread.pr_url = Some("https://github.com/example/demo/pull/1".to_owned());
            }
        }
    }
}

struct FakeTransport(Arc<Mutex<FakeT3>>);

#[async_trait]
impl McpTransport for FakeTransport {
    async fn list_tools(
        &self,
        endpoint: &str,
        token: Option<&str>,
        _timeout: std::time::Duration,
        _signal: &AbortSignal,
    ) -> Result<Vec<Value>, McpCallError> {
        let mut state = self.0.lock().expect("fake lock");
        state.check_token(token)?;
        Ok(state
            .tools_by_endpoint
            .get(endpoint)
            .cloned()
            .unwrap_or_else(|| protocol_tools_json(false)))
    }

    async fn call_tool(
        &self,
        endpoint: &str,
        token: Option<&str>,
        tool: &str,
        args: &Value,
        _timeout: std::time::Duration,
        _signal: &AbortSignal,
    ) -> Result<Value, McpCallError> {
        let mut state = self.0.lock().expect("fake lock");
        state.check_token(token)?;
        state.calls.push((endpoint.to_owned(), tool.to_owned(), args.clone()));
        Ok(envelope(tool, args, &mut state))
    }
}

fn envelope(tool: &str, args: &Value, state: &mut FakeT3) -> Value {
    let result = dispatch(tool, args, state);
    match result {
        Ok(result) => json!({
            "isError": false,
            "content": [{ "type": "text", "text": result.to_string() }],
            "structuredContent": result,
        }),
        Err(code) => json!({
            "isError": true,
            "content": [{
                "type": "text",
                "text": json!({ "_tag": "OrchestratorMcpFailure", "code": code, "message": code }).to_string(),
            }],
        }),
    }
}

fn dispatch(tool: &str, args: &Value, state: &mut FakeT3) -> Result<Value, &'static str> {
    match tool {
        "t3_project_list" => Ok(json!({
            "projects": [{
                "id": "project-1", "title": "demo", "workspaceRoot": "/srv/demo",
                "repositoryIdentity": { "canonicalKey": "github.com/example/demo" },
            }],
            "nextCursor": null,
        })),
        "orchestrator_capabilities" => Ok(json!({
            "providers": [{ "providerInstanceId": "p1", "models": [{ "id": "m1" }], "constraints": [] }],
        })),
        "t3_thread_launch" => {
            let request_id = args
                .get("clientRequestId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if let Some(existing) = state.launches.get(&request_id) {
                let thread = state.threads.get(existing).expect("thread");
                return Ok(json!({
                    "threadId": existing,
                    "link": format!("https://app.example.test/threads/env-1/{existing}"),
                    "runId": thread.runs[0].0,
                    "status": thread.runs[0].1,
                }));
            }
            let thread_id = format!("thread-{}", state.threads.len() + 1);
            state.launches.insert(request_id, thread_id.clone());
            state.threads.insert(
                thread_id.clone(),
                FakeThread {
                    title: args.get("title").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    runs: vec![("run-1".to_owned(), "preparing".to_owned())],
                    branch: None,
                    pr_url: None,
                },
            );
            Ok(json!({
                "threadId": thread_id,
                "link": format!("https://app.example.test/threads/env-1/{thread_id}"),
                "runId": "run-1",
                "status": "preparing",
            }))
        }
        "t3_thread_read" => {
            let thread_id = args.get("threadId").and_then(Value::as_str).unwrap_or_default();
            let Some(thread) = state.threads.get(thread_id) else {
                return Err("thread_not_found");
            };
            let active = thread.runs.iter().rev().find(|run| {
                matches!(run.1.as_str(), "preparing" | "starting" | "running")
            });
            let latest = thread.runs.last();
            Ok(json!({
                "thread": {
                    "threadId": thread_id,
                    "title": thread.title,
                    "link": format!("https://app.example.test/threads/env-1/{thread_id}"),
                    "status": active.or(latest).map(|run| run.1.clone())
                        .unwrap_or_else(|| "idle".to_owned()),
                    "latestRunId": latest.map(|run| run.0.clone()),
                    "activeRunId": active.map(|run| run.0.clone()),
                    "branch": thread.branch,
                    "linkedPullRequest": thread.pr_url.as_ref().map(|url| json!({ "url": url })),
                    "pendingRequestCount": 0,
                },
                "recentRuns": thread.runs.iter().rev().map(|run| json!({
                    "runId": run.0, "status": run.1,
                    "requestedAt": "2026-01-01T00:00:00Z", "completedAt": null,
                })).collect::<Vec<_>>(),
            }))
        }
        "t3_thread_send" => {
            let thread_id = args.get("threadId").and_then(Value::as_str).unwrap_or_default();
            let Some(thread) = state.threads.get_mut(thread_id) else {
                return Err("thread_not_found");
            };
            let run_id = format!("run-{}", thread.runs.len() + 1);
            thread.runs.push((run_id.clone(), "starting".to_owned()));
            Ok(json!({ "threadId": thread_id, "runId": run_id, "status": "starting" }))
        }
        "t3_thread_interrupt" => {
            let thread_id = args.get("threadId").and_then(Value::as_str).unwrap_or_default();
            let Some(thread) = state.threads.get_mut(thread_id) else {
                return Err("thread_not_found");
            };
            for run in thread.runs.iter_mut() {
                if run.1 == "preparing" || run.1 == "starting" || run.1 == "running" {
                    run.1 = "interrupted".to_owned();
                }
            }
            Ok(json!({ "threadId": thread_id, "status": "interrupted" }))
        }
        "t3_queue" => Ok(json!({ "sequence": 1 })),
        _ => Err("invalid_request"),
    }
}

struct Fx {
    org: String,
    user: String,
    user2: String,
    space: String,
    space2: String,
    bot: String,
    bot2: String,
    thread: String,
    task: String,
    run_id: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        user2: format!("user2_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        space2: format!("space2_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        bot2: format!("bot2_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        task: format!("task_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org).execute(pool).await.unwrap();
    for user in [&fx.user, &fx.user2] {
        sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
            .bind(user).bind(format!("{user}@example.test")).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
            .bind(format!("member_{user}")).bind(&fx.org).bind(user).execute(pool).await.unwrap();
    }
    for space in [&fx.space, &fx.space2] {
        sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
            .bind(space).bind(&fx.org).execute(pool).await.unwrap();
    }
    for (id, space, user) in [
        (format!("sm_{}", fx.user), &fx.space, &fx.user),
        (format!("sm2_{}", fx.user2), &fx.space, &fx.user2),
        (format!("smx_{}", fx.user), &fx.space2, &fx.user),
    ] {
        sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(id).bind(space).bind(&fx.org).bind(user).execute(pool).await.unwrap();
    }
    for bot in [&fx.bot, &fx.bot2] {
        sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#)
            .bind(bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    }
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.user).execute(pool).await.unwrap();
    fx
}

struct Rig {
    fake: Arc<Mutex<FakeT3>>,
    seam: Arc<PgUserCloudAgents>,
    store: Arc<SecretStore>,
}

fn rig(pool: &PgPool) -> Rig {
    let fake = Arc::new(Mutex::new(FakeT3::new()));
    let store = Arc::new(SecretStore::with_key("test-only-key-for-cloud-agents".to_owned()));
    let seam = Arc::new(PgUserCloudAgents::with_parts(
        pool.clone(),
        store.clone(),
        Arc::new(FakeTransport(fake.clone())),
    ));
    Rig { fake, seam, store }
}

fn valid_material(endpoint: &str, mutate: impl FnOnce(&mut Value)) -> Value {
    let now = chrono::Utc::now().timestamp_millis();
    let mut material = json!({
        "oauth": {
            "tokens": {
                "access_token": TOKEN,
                "token_type": "Bearer",
                "expires_in": 2_592_000,
                "scope": "orchestration:read orchestration:operate",
            },
            "obtainedAt": now,
            "clientInformation": { "client_id": "client-1" },
            "discoveryState": {
                "authorizationServerUrl": endpoint.strip_suffix("/mcp").unwrap_or(endpoint),
                "resourceMetadata": {
                    "resource": endpoint,
                    "resource_name": "T3 Code",
                    "authorization_servers": [endpoint.strip_suffix("/mcp").unwrap_or(endpoint)],
                    "scopes_supported": ["orchestration:read", "orchestration:operate"],
                },
            },
        },
    });
    mutate(&mut material);
    material
}

async fn connect_server(
    pool: &PgPool,
    store: &SecretStore,
    fx: &Fx,
    name: &str,
    endpoint: &str,
    material: &Value,
    enabled: bool,
    space: &str,
    all_bots: bool,
) -> String {
    let server_id = format!("server-{name}");
    let secret_id = format!("secret-{name}");
    let sealed = store
        .put(
            pool,
            &material.to_string(),
            PutOptions {
                record_id: Some(secret_id.clone()),
                ephemeral: false,
            },
        )
        .await
        .expect("seal material");
    sqlx::query(r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext) VALUES ($1, $2, $3, 'mcp_oauth', $4)"#)
        .bind(&secret_id).bind(&fx.user).bind(space).bind(&sealed.reference)
        .execute(pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO mcp_servers (id, "spaceId", "userId", slug, name, transport, endpoint, "secretId", enabled, "allBots", "updatedAt")
           VALUES ($1, $2, $3, $4, $1, 'streamable_http', $5, $6, $7, $8, now())"#,
    )
    .bind(&server_id).bind(space).bind(&fx.user).bind(name).bind(endpoint)
    .bind(&secret_id).bind(enabled).bind(all_bots)
    .execute(pool).await.unwrap();
    server_id
}

async fn assign(pool: &PgPool, fx: &Fx, server_id: &str, bot: &str, allow_all: bool, tools: Value) {
    sqlx::query(
        r#"INSERT INTO bot_mcp_servers (id, "spaceId", "botId", "serverId", "userId", "allowAllTools", "allowedTools", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, now())"#,
    )
    .bind(format!("assign-{server_id}-{bot}"))
    .bind(&fx.space).bind(bot).bind(server_id).bind(&fx.user).bind(allow_all).bind(tools)
    .execute(pool).await.unwrap();
}

fn actor(fx: &Fx) -> CloudAgentActor {
    CloudAgentActor {
        space_id: fx.space.clone(),
        user_id: fx.user.clone(),
        bot_ids: None,
    }
}

fn cx_for(fx: &Fx, bot: &str) -> CloudCallContext {
    CloudCallContext::new("op", fx.space.clone(), fx.user.clone(), bot.to_owned())
}

fn make_scope(fx: &Fx, bot: &str) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: fx.run_id.clone(),
            task_id: Some(fx.task.clone()),
            attempt_id: None,
            space_id: fx.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: bot.to_owned(),
            bot_name: "B".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: fx.user.clone(),
            thread_id: fx.thread.clone(),
            group_id: None,
            private_member_id: None,
            trigger: "user".to_owned(),
            routine_id: None,
            source_message_id: None,
            client_nonce: None,
            timezone: None,
        },
        source: RunSource::OwnerStarted,
        lease: Some(RunLease { owner: "worker-test".to_owned(), fence: 7, copy_fence: 1 }),
        disabled_tools: HashSet::new(),
        canonical: true,
        user_computer_owner: None,
        user_computer: rakazo_worker::run_tools::facts::UserComputerState::None,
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
        cloud_agent_configured: true,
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

async fn call_tool(
    pool: &PgPool,
    rig: &Rig,
    scope: RunToolScope,
    name: &str,
    args: Value,
    effect_key: &str,
) -> Result<Value, ToolError> {
    let mut deps = ToolDeps::from_pool(pool.clone(), None);
    deps.user_cloud_agents = Some(rig.seam.clone() as Arc<dyn UserCloudAgents>);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope,
        AbortSignal::new(),
        std::collections::BTreeSet::new(),
    ));
    let mut registrar = ToolRegistrar::default();
    cloud_agents::register(&mut registrar, &ctx.deps);
    let registry = Registry::build(registrar, Arc::clone(&ctx)).await.expect("registry");
    ctx.set_offered(registry.offered.clone());
    let spec = registry.spec(name).expect("tool");
    let call = ToolCall {
        name: name.to_owned(),
        args,
        execution_id: format!("exec-{}", nonce()),
        effect_id: None,
        effect_key: effect_key.to_owned(),
        observer: None,
        previously_started: false,
    };
    Ok((spec.handler)(ctx, call).await?.value)
}

fn failed_text(error: &ToolError) -> String {
    match error {
        ToolError::Failed(text) => text.clone(),
        other => panic!("expected failed, got {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn for_actor_picks_only_usable_protocol_servers() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "pick").await;
        let rig = rig(&pool);
        let endpoint = |name: &str| format!("https://t3-{name}.example.test/mcp");

        // Wrong issuer origin.
        let wrong = endpoint("wrong");
        let material = valid_material(&wrong, |material| {
            material["oauth"]["discoveryState"]["authorizationServerUrl"] =
                json!("https://issuer.example.test");
            material["oauth"]["discoveryState"]["resourceMetadata"]["authorization_servers"] =
                json!(["https://issuer.example.test"]);
        });
        connect_server(&pool, &rig.store, &fx, "b-wrong", &wrong, &material, true, &fx.space, true).await;

        // Granted read-only.
        let read_only = endpoint("readonly");
        let material = valid_material(&read_only, |material| {
            material["oauth"]["tokens"]["scope"] = json!("orchestration:read");
        });
        connect_server(&pool, &rig.store, &fx, "c-readonly", &read_only, &material, true, &fx.space, true).await;

        // Lapsed token without a refresh token.
        let lapsed = endpoint("lapsed");
        let material = valid_material(&lapsed, |material| {
            material["oauth"]["obtainedAt"] =
                json!(chrono::Utc::now().timestamp_millis() - 3_600_000);
            material["oauth"]["tokens"]["expires_in"] = json!(60);
        });
        connect_server(&pool, &rig.store, &fx, "d-lapsed", &lapsed, &material, true, &fx.space, true).await;

        // Advertises no T3 protocol.
        let empty = endpoint("empty");
        let material = valid_material(&empty, |_| {});
        connect_server(&pool, &rig.store, &fx, "e-empty", &empty, &material, true, &fx.space, true).await;
        rig.fake.lock().unwrap().tools_by_endpoint.insert(empty.clone(), Vec::new());

        // Disabled.
        let disabled = endpoint("disabled");
        let material = valid_material(&disabled, |_| {});
        connect_server(&pool, &rig.store, &fx, "f-disabled", &disabled, &material, false, &fx.space, true).await;

        // Another space.
        let other = endpoint("other");
        let material = valid_material(&other, |_| {});
        connect_server(&pool, &rig.store, &fx, "g-other", &other, &material, true, &fx.space2, true).await;

        // The usable one.
        let good = endpoint("good");
        let material = valid_material(&good, |_| {});
        let good_id = connect_server(&pool, &rig.store, &fx, "a-good", &good, &material, true, &fx.space, true).await;

        let seam: &dyn UserCloudAgents = rig.seam.as_ref();
        let first = seam.for_actor(&actor(&fx)).await.expect("connection");
        assert_eq!(first.key, format!("mcp:{good_id}"));
        assert_eq!(first.base_url.as_deref(), Some(good.as_str()));
        assert_eq!(first.space_id.as_deref(), Some(fx.space.as_str()));
        let all = seam.list_for_actor(&actor(&fx)).await;
        assert_eq!(all.len(), 1, "only the usable server connects");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn for_key_missing_server_is_expired_and_rechecks_assignments() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "key").await;
        let rig = rig(&pool);
        let seam: &dyn UserCloudAgents = rig.seam.as_ref();

        let connection = seam
            .for_key("mcp:ghost", &actor(&fx))
            .await
            .expect("expired connection");
        assert_eq!(connection.key, "mcp:ghost");
        let error = connection
            .provider
            .get("thread-1", None, &cx_for(&fx, &fx.bot.clone()))
            .await
            .expect_err("expired");
        assert_eq!(error, CloudAgentError::rejected(RejectReason::Expired));

        // With bot ids, an unassigned server answers nothing.
        let endpoint = "https://t3-mine.example.test/mcp";
        let material = valid_material(endpoint, |_| {});
        let server_id = connect_server(&pool, &rig.store, &fx, "mine", endpoint, &material, true, &fx.space, false).await;
        let mut bot_actor = actor(&fx);
        bot_actor.bot_ids = Some(vec![fx.bot.clone()]);
        assert!(seam.for_key(&format!("mcp:{server_id}"), &bot_actor).await.is_none());
        assign(&pool, &fx, &server_id, &fx.bot, true, json!([])).await;
        assert!(seam.for_key(&format!("mcp:{server_id}"), &bot_actor).await.is_some());

        // An assignment naming only other tools does not authorize.
        let mut other_actor = actor(&fx);
        other_actor.bot_ids = Some(vec![fx.bot2.clone()]);
        assign(&pool, &fx, &server_id, &fx.bot2, false, json!(["t3_project_list"])).await;
        assert!(seam.for_key(&format!("mcp:{server_id}"), &other_actor).await.is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn launch_poll_finish_wake_over_t3() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "loop").await;
        let rig = rig(&pool);
        let endpoint = "https://t3-loop.example.test/mcp";
        let material = valid_material(endpoint, |_| {});
        let server_id = connect_server(&pool, &rig.store, &fx, "loop", endpoint, &material, true, &fx.space, true).await;

        let scope = make_scope(&fx, &fx.bot.clone());
        let launched = call_tool(
            &pool,
            &rig,
            scope,
            "cloud_agent_launch",
            json!({ "prompt": "Fix it" }),
            "op-t3-loop",
        )
        .await
        .expect("launch");
        let agent_id = launched["id"].as_str().expect("id").to_owned();
        let row: sqlx::postgres::PgRow =
            sqlx::query("SELECT * FROM cloud_agents WHERE id = $1").bind(&agent_id)
                .fetch_one(&pool).await.unwrap();
        assert_eq!(row.get::<String, _>("providerKey"), format!("mcp:{server_id}"));

        let poll_deps = Arc::new(CloudAgentPollDeps {
            pool: pool.clone(),
            ring: None,
            queue: Arc::new(PgJobQueue::new(pool.clone())),
            deployment: None,
            user_cloud_agents: Some(rig.seam.clone() as Arc<dyn UserCloudAgents>),
        });
        poll_cloud_agent(&poll_deps, &agent_id).await.expect("dispatch poll");
        let row: sqlx::postgres::PgRow =
            sqlx::query("SELECT * FROM cloud_agents WHERE id = $1").bind(&agent_id)
                .fetch_one(&pool).await.unwrap();
        let remote_id = row.get::<Option<String>, _>("remoteId").expect("remote");
        assert_eq!(rig.fake.lock().unwrap().threads.len(), 1);

        rig.fake.lock().unwrap().complete(&remote_id);
        for _ in 0..6 {
            poll_cloud_agent(&poll_deps, &agent_id).await.expect("poll");
            let row: sqlx::postgres::PgRow =
                sqlx::query("SELECT * FROM cloud_agents WHERE id = $1").bind(&agent_id)
                    .fetch_one(&pool).await.unwrap();
            if row.get::<String, _>("status") == "finished" {
                break;
            }
        }
        let row: sqlx::postgres::PgRow =
            sqlx::query("SELECT * FROM cloud_agents WHERE id = $1").bind(&agent_id)
                .fetch_one(&pool).await.unwrap();
        assert_eq!(row.get::<String, _>("status"), "finished");
        let wakes: i64 = sqlx::query_scalar("SELECT count(*) FROM runs WHERE trigger = 'cloud_agent'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(wakes, 1);

        // A reply from the other bot is refused as unknown.
        let scope2 = make_scope(&fx, &fx.bot2.clone());
        let error = call_tool(
            &pool,
            &rig,
            scope2,
            "cloud_agent_reply",
            json!({ "id": agent_id.clone(), "prompt": "hi" }),
            "op-t3-other",
        )
        .await
        .expect_err("cross bot reply");
        assert_eq!(failed_text(&error), "Unknown cloud agent.");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn revoked_assignment_stops_launches_but_not_reads() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "revoke").await;
        let rig = rig(&pool);
        let endpoint = "https://t3-revoke.example.test/mcp";
        let material = valid_material(endpoint, |_| {});
        let server_id = connect_server(&pool, &rig.store, &fx, "revoke", endpoint, &material, true, &fx.space, false).await;
        assign(&pool, &fx, &server_id, &fx.bot, true, json!([])).await;

        let seam: &dyn UserCloudAgents = rig.seam.as_ref();
        let mut bot_actor = actor(&fx);
        bot_actor.bot_ids = Some(vec![fx.bot.clone()]);
        let connection = seam.for_actor(&bot_actor).await.expect("connection");
        let launched = connection
            .provider
            .launch(
                &rakazo_adapters::cloud_agents::LaunchRequest {
                    idempotency_key: "k1".to_owned(),
                    prompt: "Task".to_owned(),
                    repository: None,
                    images: Vec::new(),
                    open_pr: None,
                },
                &cx_for(&fx, &fx.bot.clone()),
            )
            .await
            .expect("launch");
        rig.fake.lock().unwrap().complete(&launched.id);

        sqlx::query("DELETE FROM bot_mcp_servers WHERE \"serverId\" = $1").bind(&server_id)
            .execute(&pool).await.unwrap();
        let error = connection
            .provider
            .launch(
                &rakazo_adapters::cloud_agents::LaunchRequest {
                    idempotency_key: "k2".to_owned(),
                    prompt: "Task".to_owned(),
                    repository: None,
                    images: Vec::new(),
                    open_pr: None,
                },
                &cx_for(&fx, &fx.bot.clone()),
            )
            .await
            .expect_err("revoked launch");
        assert_eq!(error, CloudAgentError::rejected(RejectReason::Expired));
        let read = connection
            .provider
            .get(&launched.id, None, &cx_for(&fx, &fx.bot.clone()))
            .await
            .expect("read still works");
        assert_eq!(read.status, rakazo_adapters::cloud_agents::CloudAgentStatus::Finished);
        assert_eq!(rig.fake.lock().unwrap().threads.len(), 1, "no second launch reached T3");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn token_rejected_drops_grant_and_ends_expired() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "drop").await;
        let rig = rig(&pool);
        let endpoint = "https://t3-drop.example.test/mcp";
        let material = valid_material(endpoint, |_| {});
        let server_id = connect_server(&pool, &rig.store, &fx, "drop", endpoint, &material, true, &fx.space, true).await;

        let scope = make_scope(&fx, &fx.bot.clone());
        let launched = call_tool(
            &pool,
            &rig,
            scope,
            "cloud_agent_launch",
            json!({ "prompt": "Fix it" }),
            "op-t3-drop",
        )
        .await
        .expect("launch");
        let agent_id = launched["id"].as_str().expect("id").to_owned();

        let poll_deps = Arc::new(CloudAgentPollDeps {
            pool: pool.clone(),
            ring: None,
            queue: Arc::new(PgJobQueue::new(pool.clone())),
            deployment: None,
            user_cloud_agents: Some(rig.seam.clone() as Arc<dyn UserCloudAgents>),
        });
        // The stored token stops being accepted.
        rig.fake.lock().unwrap().expected_token = "rotated".to_owned();
        poll_cloud_agent(&poll_deps, &agent_id).await.expect("poll");
        let row: sqlx::postgres::PgRow =
            sqlx::query("SELECT * FROM cloud_agents WHERE id = $1").bind(&agent_id)
                .fetch_one(&pool).await.unwrap();
        assert_eq!(row.get::<String, _>("status"), "expired");

        // The dead grant was dropped from the secret.
        let ciphertext: String = sqlx::query_scalar("SELECT ciphertext FROM secrets WHERE id = $1")
            .bind("secret-drop").fetch_one(&pool).await.unwrap();
        let opened = rig.store.load(&ciphertext, "secret-drop").await.expect("load");
        let material: Value = serde_json::from_str(opened.as_str()).expect("material");
        assert!(material.pointer("/oauth/tokens").is_none(), "tokens dropped: {material}");

        let seam: &dyn UserCloudAgents = rig.seam.as_ref();
        assert!(seam.for_actor(&actor(&fx)).await.is_none(), "server no longer usable");
        let _ = server_id;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn renew_adopts_grant_rotated_by_another_process() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "adopt").await;
        let rig = rig(&pool);
        let endpoint = "https://t3-adopt.example.test/mcp";
        // Expired token with a refresh token held.
        let material = valid_material(endpoint, |material| {
            material["oauth"]["tokens"]["access_token"] = json!("old-token");
            material["oauth"]["tokens"]["refresh_token"] = json!("refresh-old");
            material["oauth"]["obtainedAt"] =
                json!(chrono::Utc::now().timestamp_millis() - 7_200_000);
            material["oauth"]["tokens"]["expires_in"] = json!(3600);
        });
        let server_id = connect_server(&pool, &rig.store, &fx, "adopt", endpoint, &material, true, &fx.space, true).await;

        let seam: &dyn UserCloudAgents = rig.seam.as_ref();
        // Existing agent: for_key does not need it to
        // be startable, so the held expired grant loads.
        let connection = seam.for_key(&format!("mcp:{server_id}"), &actor(&fx)).await.expect("connection");

        // Another process rotated the stored grant.
        let rotated = valid_material(endpoint, |material| {
            material["oauth"]["tokens"]["access_token"] = json!(TOKEN);
            material["oauth"]["tokens"]["refresh_token"] = json!("refresh-new");
        });
        let sealed = rig.store.put(&pool, &rotated.to_string(), PutOptions {
            record_id: Some("secret-adopt".to_owned()),
            ephemeral: false,
        }).await.expect("seal rotated");
        sqlx::query("UPDATE secrets SET ciphertext = $2 WHERE id = $1")
            .bind("secret-adopt").bind(&sealed.reference).execute(&pool).await.unwrap();

        let launched = connection
            .provider
            .launch(
                &rakazo_adapters::cloud_agents::LaunchRequest {
                    idempotency_key: "adopt-1".to_owned(),
                    prompt: "Task".to_owned(),
                    repository: None,
                    images: Vec::new(),
                    open_pr: None,
                },
                &cx_for(&fx, &fx.bot.clone()),
            )
            .await
            .expect("launch adopts rotated grant");
        assert!(launched.id.starts_with("thread-"));
        assert_eq!(
            rig.fake.lock().unwrap().last_token.as_deref(),
            Some(TOKEN),
            "the adopted token was the one sent"
        );
    })
    .await;
}
