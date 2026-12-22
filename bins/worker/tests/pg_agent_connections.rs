#![allow(dead_code, clippy::too_many_arguments)]

//! MSG-28 acceptance: bots of different people — the
//! connection request, its approval-card preparation and
//! answer, and messaging over an approved connection,
//! at the db layer and through the executor (offers,
//! mandatory card, private-chat refusal).

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::types::AbortSignal;
use rakazo_adapters::types::BoxFuture;
use rakazo_db::agent_messages::{
    AgentResult, connect_agent, message_agent, prepare_agent_connection_response,
    respond_agent_connection,
};
use rakazo_db::bot_messages::{BotRunRef, BotSender};
use rakazo_worker::run_tools::agent_connections;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::{CallGate, Decision, RunToolExecutor};
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::registry::ToolSpec;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{PreparedCall, ToolCall, ToolError};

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
    user_a: String,
    user_b: String,
    user_c: String,
    space_a: String,
    space_b: String,
    bot_a: String,
    bot_b: String,
    bot_c: String,
    thread_a: String,
    thread_b: String,
    run_a: String,
    attempt_a: String,
    run_b: String,
    attempt_b: String,
}

async fn add_user(pool: &PgPool, org: &str, user: &str, name: &str, space: &str) {
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $3, now(), now())"#)
        .bind(user).bind(format!("{user}@example.test")).bind(name).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{user}")).bind(org).bind(user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("sm_{user}")).bind(space).bind(org).bind(user).execute(pool).await.unwrap();
}

async fn add_bot(
    pool: &PgPool,
    id: &str,
    space: &str,
    user: &str,
    name: &str,
    mode: &str,
    cross: bool,
    archived: bool,
    thread: &str,
) {
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "crossSpaceCommunication", "archivedAt", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, 'blue', $5, $6, CASE WHEN $7 THEN now() END, now(), now())"#)
        .bind(id).bind(space).bind(user).bind(name).bind(mode).bind(cross).bind(archived).execute(pool).await.unwrap();
    if !thread.is_empty() {
        sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(thread).bind(space).bind(user).bind(id).execute(pool).await.unwrap();
    }
}

async fn add_identity(
    pool: &PgPool,
    id: &str,
    provider: &str,
    address: &str,
    user: &str,
    space: &str,
    bot: &str,
) {
    sqlx::query(r#"INSERT INTO messaging_identities (id, provider, address, "userId", "spaceId", "botId", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, now(), now())"#)
        .bind(id).bind(provider).bind(address).bind(user).bind(space).bind(bot).execute(pool).await.unwrap();
}

async fn seed_run(
    pool: &PgPool,
    space: &str,
    user: &str,
    bot: &str,
    thread: &str,
    run_id: &str,
    attempt_id: &str,
    source: Option<&str>,
) {
    let task_id = format!("task_{run_id}");
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&task_id).bind(space).bind(bot).bind(thread).bind(user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "sourceMessageId", "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', $7, 'worker-test', 7, now(), now())"#)
        .bind(run_id).bind(space).bind(bot).bind(thread).bind(&task_id).bind(user).bind(source).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(attempt_id).bind(run_id).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), 'user')"#)
        .bind(run_id).bind(bot).bind(thread).bind(&task_id).bind(space).bind(user).execute(pool).await.unwrap();
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let m = |s: &str| format!("{s}_{tag}_{run}");
    let fx = Fx {
        org: m("org"),
        user_a: m("usera"),
        user_b: m("userb"),
        user_c: m("userc"),
        space_a: m("spacea"),
        space_b: m("spaceb"),
        bot_a: m("bota"),
        bot_b: m("botb"),
        bot_c: m("botc"),
        thread_a: m("threada"),
        thread_b: m("threadb"),
        run_a: m("runa"),
        attempt_a: m("atta"),
        run_b: m("runb"),
        attempt_b: m("attb"),
    };
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'SA')"#)
        .bind(&fx.space_a)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'SB')"#)
        .bind(&fx.space_b)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    add_user(pool, &fx.org, &fx.user_a, "Alice A", &fx.space_a).await;
    add_user(pool, &fx.org, &fx.user_b, "Bob B", &fx.space_b).await;
    add_user(pool, &fx.org, &fx.user_c, "Carol C", &fx.space_a).await;
    add_bot(
        pool,
        &fx.bot_a,
        &fx.space_a,
        &fx.user_a,
        "Alpha",
        "shared",
        true,
        false,
        &fx.thread_a,
    )
    .await;
    add_bot(
        pool,
        &fx.bot_b,
        &fx.space_b,
        &fx.user_b,
        "Beta",
        "shared",
        true,
        false,
        &fx.thread_b,
    )
    .await;
    add_bot(
        pool,
        &fx.bot_c,
        &fx.space_a,
        &fx.user_c,
        "Gamma",
        "shared",
        true,
        false,
        "",
    )
    .await;
    add_identity(
        pool,
        &m("ida"),
        "slack",
        "addr-a",
        &fx.user_a,
        &fx.space_a,
        &fx.bot_a,
    )
    .await;
    add_identity(
        pool,
        &m("idb"),
        "slack",
        "addr-b",
        &fx.user_b,
        &fx.space_b,
        &fx.bot_b,
    )
    .await;
    add_identity(
        pool,
        &m("idc"),
        "slack",
        "addr-c",
        &fx.user_c,
        &fx.space_a,
        &fx.bot_c,
    )
    .await;
    seed_run(
        pool,
        &fx.space_a,
        &fx.user_a,
        &fx.bot_a,
        &fx.thread_a,
        &fx.run_a,
        &fx.attempt_a,
        None,
    )
    .await;
    seed_run(
        pool,
        &fx.space_b,
        &fx.user_b,
        &fx.bot_b,
        &fx.thread_b,
        &fx.run_b,
        &fx.attempt_b,
        None,
    )
    .await;
    fx
}

fn sender_a(fx: &Fx) -> BotSender {
    BotSender {
        id: fx.bot_a.clone(),
        name: "Alpha".to_owned(),
    }
}

fn run_a(fx: &Fx) -> BotRunRef {
    BotRunRef {
        id: fx.run_a.clone(),
        space_id: fx.space_a.clone(),
        thread_id: fx.thread_a.clone(),
        bot_id: fx.bot_a.clone(),
        user_id: fx.user_a.clone(),
        source_message_id: None,
    }
}

fn no_reply_only() -> HashSet<String> {
    HashSet::new()
}

async fn conn_row(pool: &PgPool, req: &str, tgt: &str) -> Option<(String, String, i32)> {
    sqlx::query_as(
        r#"SELECT id, status, "requestVersion" FROM agent_connections
           WHERE "requesterBotId" = $1 AND "targetBotId" = $2"#,
    )
    .bind(req)
    .bind(tgt)
    .fetch_optional(pool)
    .await
    .unwrap()
}

fn refused_text<T>(result: AgentResult<T>) -> String {
    match result {
        AgentResult::Ok(_) => panic!("expected refusal"),
        AgentResult::Refused(text) => text,
    }
}

/// Cases 2-5: identical refusals, first request with its
/// invitation, declined reopened, concurrent first pair.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_connect_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "conn").await;
        let sender = sender_a(&fx);
        let generic = "no agent can be reached at that address";

        // Unknown address.
        let r = connect_agent(&pool, &sender, Some("nope"), &no_reply_only()).await.unwrap();
        assert_eq!(refused_text(r), generic);
        // Address exists only on another platform.
        let bot_tg = format!("bottg_{}", nonce());
        add_bot(&pool, &bot_tg, &fx.space_b, &fx.user_b, "Tg", "shared", true, false, "").await;
        add_identity(&pool, &format!("id_tg_{}", nonce()), "telegram", "addr-tg", &fx.user_b, &fx.space_b, &bot_tg).await;
        let r = connect_agent(&pool, &sender, Some("addr-tg"), &no_reply_only()).await.unwrap();
        assert_eq!(refused_text(r), generic);
        // Archived target.
        let bot_arch = format!("botarch_{}", nonce());
        add_bot(&pool, &bot_arch, &fx.space_b, &fx.user_b, "Arch", "shared", true, true, "").await;
        add_identity(&pool, &format!("id_arch_{}", nonce()), "slack", "addr-arch", &fx.user_b, &fx.space_b, &bot_arch).await;
        let r = connect_agent(&pool, &sender, Some("addr-arch"), &no_reply_only()).await.unwrap();
        assert_eq!(refused_text(r), generic);
        // Switch off at the target.
        let bot_off = format!("botoff_{}", nonce());
        add_bot(&pool, &bot_off, &fx.space_b, &fx.user_b, "Off", "shared", false, false, "").await;
        add_identity(&pool, &format!("id_off_{}", nonce()), "slack", "addr-off", &fx.user_b, &fx.space_b, &bot_off).await;
        let r = connect_agent(&pool, &sender, Some("addr-off"), &no_reply_only()).await.unwrap();
        assert_eq!(refused_text(r), generic);
        // Itself and unlinked sender.
        let r = connect_agent(&pool, &sender, Some("addr-a"), &no_reply_only()).await.unwrap();
        assert_eq!(refused_text(r), "a bot cannot connect to itself");
        let bot_plain = format!("botplain_{}", nonce());
        add_bot(&pool, &bot_plain, &fx.space_a, &fx.user_a, "Plain", "shared", true, false, "").await;
        let plain = BotSender { id: bot_plain, name: "Plain".to_owned() };
        let r = connect_agent(&pool, &plain, Some("addr-b"), &no_reply_only()).await.unwrap();
        assert_eq!(refused_text(r), "only chat-linked agents can use agent connections");
        let r = connect_agent(&pool, &sender, Some("  "), &no_reply_only()).await.unwrap();
        assert_eq!(refused_text(r), "address is required");

        // First request: row, invitation, send job woken.
        let r = connect_agent(&pool, &sender, Some("addr-b"), &no_reply_only()).await.unwrap();
        match r {
            AgentResult::Ok(status) => assert_eq!(status, "pending"),
            AgentResult::Refused(text) => panic!("connect refused: {text}"),
        }
        let (conn_id, status, version) = conn_row(&pool, &fx.bot_a, &fx.bot_b).await.unwrap();
        assert_eq!((status.as_str(), version), ("pending", 1));
        let key = format!("connect:{}:{}", fx.bot_a, fx.bot_b);
        let (out_id, body): (String, String) = sqlx::query_as(
            r#"SELECT id, body FROM messaging_outbound WHERE "idempotencyKey" = $1"#,
        )
        .bind(&key)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            body,
            "Alice's agent (Alpha) wants to connect with your agent. Reply YES to allow, NO to decline."
        );
        let jobs: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM rakazo_jobs WHERE key = $1 AND "run_at" <= now()"#,
        )
        .bind(format!("messaging.send:{out_id}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(jobs, 1, "send job due now after commit");

        // Pending again: nothing changes.
        let r = connect_agent(&pool, &sender, Some("addr-b"), &no_reply_only()).await.unwrap();
        assert!(matches!(r, AgentResult::Ok(ref s) if s == "pending"));
        assert_eq!(conn_row(&pool, &fx.bot_a, &fx.bot_b).await.unwrap().2, 1);

        // Declined earlier: reopened, version higher.
        sqlx::query(r#"UPDATE agent_connections SET status = 'declined' WHERE id = $1"#)
            .bind(&conn_id)
            .execute(&pool)
            .await
            .unwrap();
        let r = connect_agent(&pool, &sender, Some("addr-b"), &no_reply_only()).await.unwrap();
        assert!(matches!(r, AgentResult::Ok(ref s) if s == "pending"));
        let rows: Vec<String> = sqlx::query_scalar(
            r#"SELECT id FROM messaging_outbound WHERE "idempotencyKey" = $1"#,
        )
        .bind(&key)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "invitation replaced whole");
        assert_eq!(conn_row(&pool, &fx.bot_a, &fx.bot_b).await.unwrap().2, 2);
    })
    .await;
}

/// Case 5: two first requests at once leave one row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_connect_concurrent_pair() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "concr").await;
        let sender = sender_a(&fx);
        let empty = no_reply_only();
        let (a, b) = tokio::join!(
            connect_agent(&pool, &sender, Some("addr-b"), &empty),
            connect_agent(&pool, &sender, Some("addr-b"), &empty),
        );
        for r in [a, b] {
            match r.unwrap() {
                AgentResult::Ok(status) => assert_eq!(status, "pending"),
                AgentResult::Refused(text) => panic!("concurrent connect refused: {text}"),
            }
        }
        let count: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM agent_connections WHERE "requesterBotId" = $1 AND "targetBotId" = $2"#,
        )
        .bind(&fx.bot_a)
        .bind(&fx.bot_b)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
    })
    .await;
}

/// Case 7: a reply-only platform records no invitation
/// and deletes a stale one.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_connect_reply_only() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "reply").await;
        let run = nonce();
        let bot_a2 = format!("bota2_{run}");
        let bot_b2 = format!("botb2_{run}");
        add_bot(&pool, &bot_a2, &fx.space_a, &fx.user_a, "Alpha2", "shared", true, false, "").await;
        add_bot(&pool, &bot_b2, &fx.space_b, &fx.user_b, "Beta2", "shared", true, false, "").await;
        add_identity(&pool, &format!("id_linq_a_{run}"), "linq", "addr-a-linq", &fx.user_a, &fx.space_a, &bot_a2).await;
        add_identity(&pool, &format!("id_linq_b_{run}"), "linq", "addr-b-linq", &fx.user_b, &fx.space_b, &bot_b2).await;
        let key = format!("connect:{bot_a2}:{bot_b2}");
        sqlx::query(
            r#"INSERT INTO messaging_outbound (id, "idempotencyKey", kind, "identityId", body, status, "createdAt", "updatedAt")
               VALUES ($1, $2, 'dm', $3, 'stale', 'pending', now(), now())"#,
        )
        .bind(format!("out_stale_{run}"))
        .bind(&key)
        .bind(format!("id_linq_b_{run}"))
        .execute(&pool)
        .await
        .unwrap();
        let mut reply_only = HashSet::new();
        reply_only.insert("linq".to_owned());
        let sender2 = BotSender { id: bot_a2.clone(), name: "Alpha2".to_owned() };
        let r = connect_agent(&pool, &sender2, Some("addr-b-linq"), &reply_only)
            .await
            .unwrap();
        match r {
            AgentResult::Ok(status) => assert_eq!(status, "pending"),
            AgentResult::Refused(text) => panic!("connect refused: {text}"),
        }
        let left: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messaging_outbound WHERE "idempotencyKey" = $1"#,
        )
        .bind(&key)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(left, 0, "stale invite retired, none recorded");
    })
    .await;
}

/// Cases 8-9: the card captures the newest pending; the
/// answer goes to exactly that id and version.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_respond_exact_request() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "resp").await;
        let run = nonce();
        let ins = |id: &str, req: &str, ts: &str| {
            let pool = pool.clone();
            let id = id.to_owned();
            let req = req.to_owned();
            let ts = ts.to_owned();
            let tgt = fx.bot_b.clone();
            async move {
                sqlx::query(
                    r#"INSERT INTO agent_connections (id, "requesterBotId", "targetBotId", status, "requestVersion", "createdAt", "updatedAt")
                       VALUES ($1, $2, $3, 'pending', 1, $4::timestamp, $4::timestamp)"#,
                )
                .bind(&id)
                .bind(&req)
                .bind(&tgt)
                .bind(&ts)
                .execute(&pool)
                .await
                .unwrap();
            }
        };
        ins(&format!("conn_a_{run}"), &fx.bot_a, "2026-01-01T00:00:00Z").await;
        ins(&format!("conn_c_{run}"), &fx.bot_c, "2026-01-02T00:00:00Z").await;

        // Newest pending is the card's request (case 8).
        let prepared = prepare_agent_connection_response(&pool, &fx.bot_b, true)
            .await
            .unwrap()
            .expect("pending exists");
        assert_eq!(prepared["connection_id"], format!("conn_c_{run}"));
        assert_eq!(prepared["requester_name"], "Gamma");
        assert_eq!(prepared["requester_address"], "addr-c");
        assert_eq!(prepared["requester_provider"], "slack");
        assert_eq!(prepared["accept"], true);

        // A newer request arriving after the card does not
        // redirect the approved answer.
        let bot_d = format!("botd_{run}");
        add_bot(&pool, &bot_d, &fx.space_a, &fx.user_c, "Delta", "shared", true, false, "").await;
        add_identity(&pool, &format!("id_d_{run}"), "slack", "addr-d", &fx.user_c, &fx.space_a, &bot_d).await;
        ins(&format!("conn_new_{run}"), &bot_d, "2026-01-03T00:00:00Z").await;
        let r = respond_agent_connection(
            &pool,
            &fx.bot_b,
            true,
            prepared["connection_id"].as_str().unwrap(),
            prepared["connection_version"].as_i64().unwrap(),
        )
        .await
        .unwrap();
        match r {
            AgentResult::Ok(status) => assert_eq!(status, "approved"),
            AgentResult::Refused(text) => panic!("respond refused: {text}"),
        }
        let new_status: String = sqlx::query_scalar(
            r#"SELECT status FROM agent_connections WHERE id = $1"#,
        )
        .bind(format!("conn_new_{run}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(new_status, "pending", "the newer request is untouched");

        // Version moved after the card: no longer pending (case 9).
        let prepared2 = prepare_agent_connection_response(&pool, &fx.bot_b, false)
            .await
            .unwrap()
            .expect("pending exists");
        let target_id = prepared2["connection_id"].as_str().unwrap().to_owned();
        let target_version = prepared2["connection_version"].as_i64().unwrap();
        sqlx::query(r#"UPDATE agent_connections SET "requestVersion" = "requestVersion" + 1 WHERE id = $1"#)
            .bind(&target_id)
            .execute(&pool)
            .await
            .unwrap();
        let r = respond_agent_connection(&pool, &fx.bot_b, false, &target_id, target_version)
            .await
            .unwrap();
        assert_eq!(refused_text(r), "no pending connection request");
    })
    .await;
}

/// Cases 11-13 (db layer): both directions over an
/// approved connection, the target-space rows, replay,
/// hop limit, switch-off, and the revoke race.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_message_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "msg").await;
        let run = nonce();
        let sender = sender_a(&fx);
        let lease = Some(("worker-test", 7));

        // Without a connection: the generic text.
        let r = message_agent(
            &pool,
            None,
            &run_a(&fx),
            &sender,
            Some("addr-b"),
            "hello",
            Some(format!("k0_{run}")),
            lease,
        )
        .await
        .unwrap();
        assert_eq!(refused_text(r), "no agent can be reached at that address");

        // Approve, then deliver a→b (case 12 rows).
        sqlx::query(
            r#"INSERT INTO agent_connections (id, "requesterBotId", "targetBotId", status, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'approved', now(), now())"#,
        )
        .bind(format!("conn_ab_{run}"))
        .bind(&fx.bot_a)
        .bind(&fx.bot_b)
        .execute(&pool)
        .await
        .unwrap();
        let key = format!("k1_{run}");
        let r = message_agent(
            &pool,
            None,
            &run_a(&fx),
            &sender,
            Some("addr-b"),
            "hello beta",
            Some(key.clone()),
            lease,
        )
        .await
        .unwrap();
        let delivered = match r {
            AgentResult::Ok(d) => d,
            AgentResult::Refused(text) => panic!("delivery refused: {text}"),
        };
        assert_eq!(delivered.bot_id, fx.bot_b);
        assert_eq!(delivered.name, "Beta");
        assert!(!delivered.replayed);
        let inbound: Value = sqlx::query_scalar(
            r#"SELECT blocks FROM messages WHERE "threadId" = $1 AND role = 'user'"#,
        )
        .bind(&fx.thread_b)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(inbound[0]["kind"], "bot_message_received");
        assert_eq!(inbound[0]["fromBotId"], fx.bot_a);
        assert_eq!(inbound[0]["text"], "hello beta");
        assert_eq!(inbound[0]["hop"], 1);
        assert!(inbound[0].get("intent").is_none(), "no intent across spaces");
        let (task_space, task_user): (String, String) = sqlx::query_as(
            r#"SELECT t."spaceId", t."userId" FROM runs r JOIN tasks t ON t.id = r."taskId"
               WHERE r."threadId" = $1 AND r.trigger = 'bot_message'"#,
        )
        .bind(&fx.thread_b)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((task_space.as_str(), task_user.as_str()), (fx.space_b.as_str(), fx.user_b.as_str()));
        let outbound: Value = sqlx::query_scalar(
            r#"SELECT blocks FROM messages WHERE "threadId" = $1 AND role = 'bot'"#,
        )
        .bind(&fx.thread_a)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(outbound[0]["kind"], "bot_message_sent");
        assert_eq!(outbound[0]["toBotId"], fx.bot_b);

        // Same key again: replayed, still one message (case 13).
        let r = message_agent(
            &pool,
            None,
            &run_a(&fx),
            &sender,
            Some("addr-b"),
            "hello beta",
            Some(key),
            lease,
        )
        .await
        .unwrap();
        match r {
            AgentResult::Ok(d) => assert!(d.replayed),
            AgentResult::Refused(text) => panic!("replay refused: {text}"),
        }
        let inbound_count: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messages WHERE "threadId" = $1 AND role = 'user'"#,
        )
        .bind(&fx.thread_b)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(inbound_count, 1);

        // b→a over the same approved row.
        let run_b = BotRunRef {
            id: fx.run_b.clone(),
            space_id: fx.space_b.clone(),
            thread_id: fx.thread_b.clone(),
            bot_id: fx.bot_b.clone(),
            user_id: fx.user_b.clone(),
            source_message_id: None,
        };
        let sender_b = BotSender { id: fx.bot_b.clone(), name: "Beta".to_owned() };
        let r = message_agent(
            &pool,
            None,
            &run_b,
            &sender_b,
            Some("addr-a"),
            "reply from beta",
            Some(format!("k2_{run}")),
            lease,
        )
        .await
        .unwrap();
        match r {
            AgentResult::Ok(d) => assert_eq!(d.bot_id, fx.bot_a),
            AgentResult::Refused(text) => panic!("reverse delivery refused: {text}"),
        }

        // Hop 101: source message already at hop 100.
        let source_id = format!("msg_hop_{run}");
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, "botId", blocks, "createdAt")
               VALUES ($1, $2, 50, 'user', $3, $4, now())"#,
        )
        .bind(&source_id)
        .bind(&fx.thread_a)
        .bind(&fx.bot_b)
        .bind(json!([{"kind": "bot_message_received", "fromBotId": fx.bot_b, "fromBotName": "Beta", "text": "old", "hop": 100}]))
        .execute(&pool)
        .await
        .unwrap();
        let mut hop_run = run_a(&fx);
        hop_run.source_message_id = Some(source_id);
        let r = message_agent(
            &pool,
            None,
            &hop_run,
            &sender,
            Some("addr-b"),
            "one too far",
            Some(format!("k3_{run}")),
            lease,
        )
        .await
        .unwrap();
        assert!(refused_text(r).contains("bot-to-bot message limit reached"));

        // Switch turned off meanwhile: refused in the transaction.
        sqlx::query(r#"UPDATE bots SET "crossSpaceCommunication" = false WHERE id = $1"#)
            .bind(&fx.bot_b)
            .execute(&pool)
            .await
            .unwrap();
        let r = message_agent(
            &pool,
            None,
            &run_a(&fx),
            &sender,
            Some("addr-b"),
            "still there?",
            Some(format!("k4_{run}")),
            lease,
        )
        .await
        .unwrap();
        assert_eq!(refused_text(r), "no agent can be reached at that address");
        sqlx::query(r#"UPDATE bots SET "crossSpaceCommunication" = true WHERE id = $1"#)
            .bind(&fx.bot_b)
            .execute(&pool)
            .await
            .unwrap();

        // Revoke racing a delivery: delivered before, or
        // refused as no longer approved — never half-way.
        let revoke = async {
            sqlx::query(
                r#"UPDATE agent_connections SET status = 'revoked', "updatedAt" = now()
                   WHERE "requesterBotId" = $1 AND "targetBotId" = $2 AND status = 'approved'"#,
            )
            .bind(&fx.bot_a)
            .bind(&fx.bot_b)
            .execute(&pool)
            .await
            .unwrap()
            .rows_affected()
        };
        let race_run = run_a(&fx);
        let send = message_agent(
            &pool,
            None,
            &race_run,
            &sender,
            Some("addr-b"),
            "racing revoke",
            Some(format!("k5_{run}")),
            lease,
        );
        let (sent, revoked_rows) = tokio::join!(send, revoke);
        let sent = sent.unwrap();
        match &sent {
            AgentResult::Ok(_) => {
                let exists: i64 = sqlx::query_scalar(
                    r#"SELECT count(*) FROM messages WHERE "threadId" = $1 AND "clientNonce" = $2"#,
                )
                .bind(&fx.thread_b)
                .bind(format!("agent-message:k5_{run}"))
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(exists, 1, "delivered means the message landed");
            }
            AgentResult::Refused(text) => {
                assert!(
                    text == "connection is no longer approved" || text.contains("no agent can be reached"),
                    "unexpected refusal: {text}"
                );
                assert_eq!(revoked_rows, 1, "refusal came from the landed revoke");
            }
        }
    })
    .await;
}

// ---- tool layer (cases 1, 10, and the executor paths) ----

struct Knobs {
    user: String,
    bot: String,
    bot_name: String,
    space: String,
    thread: String,
    run_id: String,
    attempt: String,
    trigger: String,
    private_member: Option<String>,
    owner_routine: bool,
    enabled: bool,
}

fn knobs_a(fx: &Fx) -> Knobs {
    Knobs {
        user: fx.user_a.clone(),
        bot: fx.bot_a.clone(),
        bot_name: "Alpha".to_owned(),
        space: fx.space_a.clone(),
        thread: fx.thread_a.clone(),
        run_id: fx.run_a.clone(),
        attempt: fx.attempt_a.clone(),
        trigger: "user".to_owned(),
        private_member: None,
        owner_routine: false,
        enabled: true,
    }
}

fn knobs_b(fx: &Fx) -> Knobs {
    Knobs {
        user: fx.user_b.clone(),
        bot: fx.bot_b.clone(),
        bot_name: "Beta".to_owned(),
        space: fx.space_b.clone(),
        thread: fx.thread_b.clone(),
        run_id: fx.run_b.clone(),
        attempt: fx.attempt_b.clone(),
        trigger: "user".to_owned(),
        private_member: None,
        owner_routine: false,
        enabled: true,
    }
}

fn scope(fx: &Fx, k: &Knobs) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: k.run_id.clone(),
            task_id: Some(format!("task_{}", k.run_id)),
            attempt_id: Some(k.attempt.clone()),
            space_id: k.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: k.bot.clone(),
            bot_name: k.bot_name.clone(),
            bot_owner_id: k.user.clone(),
            user_id: k.user.clone(),
            thread_id: k.thread.clone(),
            group_id: None,
            private_member_id: k.private_member.clone(),
            trigger: k.trigger.clone(),
            routine_id: None,
            source_message_id: None,
            client_nonce: None,
            timezone: None,
        },
        source: if k.private_member.is_some() {
            RunSource::PrivateChat
        } else {
            RunSource::OwnerStarted
        },
        lease: Some(RunLease {
            owner: "worker-test".to_owned(),
            fence: 7,
            copy_fence: 1,
        }),
        disabled_tools: HashSet::new(),
        canonical: true,
        user_computer_owner: None,
        user_computer: rakazo_worker::run_tools::facts::UserComputerState::None,
        user_computer_connected: false,
        phone_app_usage: false,
        owner_computer_routine: k.owner_routine,
        user_computer_shell: false,
        user_computer_screen: false,
        media_images_enabled: false,
        media_video_enabled: false,
        has_teammates: false,
        agent_connections_enabled: k.enabled,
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
        email_inbox: false,
        email_send: false,
        email_claim: false,
    }
}

async fn build_only(pool: &PgPool, fx: &Fx, k: &Knobs) -> (Registry, Arc<RunToolContext>) {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    agent_connections::register(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx, k),
        AbortSignal::new(),
        BTreeSet::new(),
    ));
    let registry = Registry::build(registrar, Arc::clone(&ctx))
        .await
        .expect("registry builds");
    (registry, ctx)
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    k: &Knobs,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    let (registry, ctx) = build_only(pool, fx, k).await;
    ctx.set_offered(registry.offered.clone());
    let executor = Arc::new(RunToolExecutor::new(
        Arc::clone(&ctx),
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        Arc::new(AllowGate),
    ));
    (executor, ctx)
}

/// Test gate: the person always says yes, so the
/// mandatory respond tool runs end to end (its card and
/// mandatory flag are asserted at prepare level above).
struct AllowGate;

impl CallGate for AllowGate {
    fn decide<'a>(
        &'a self,
        _ctx: Arc<RunToolContext>,
        _prepared: &'a PreparedCall,
        _row: Option<&'a rakazo_db::external_effects::EffectRow>,
        _execution_id: &'a str,
    ) -> BoxFuture<'a, Decision> {
        Box::pin(async { Decision::Run { reviewed: false } })
    }

    fn needs_person(
        &self,
        _ctx: &RunToolContext,
        _prepared: &PreparedCall,
        _spec: &ToolSpec,
        _execution_id: &str,
    ) -> bool {
        false
    }
}

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall {
        name: name.to_owned(),
        args,
        execution_id: format!("exec-{}", nonce()),
        effect_id: None,
        effect_key: format!("effect-{}", nonce()),
        observer: None,
        previously_started: false,
    }
}

const NAMES: [&str; 3] = ["connect_agent", "respond_agent_connection", "message_agent"];

/// Case 1: one missing condition at a time hides all three.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_agent_offers_table() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "offers").await;
        let (plain, _) = build_only(&pool, &fx, &knobs_a(&fx)).await;
        for name in NAMES {
            assert!(plain.is_offered(name), "{name} offered");
        }
        let mut offs: Vec<(&str, Knobs)> = Vec::new();
        let mut k = knobs_a(&fx);
        k.enabled = false;
        offs.push(("no shared identity / creator fact", k));
        let mut k = knobs_a(&fx);
        k.owner_routine = true;
        offs.push(("owner computer routine", k));
        let mut k = knobs_a(&fx);
        k.private_member = Some(fx.user_a.clone());
        offs.push(("member private chat", k));
        let mut k = knobs_a(&fx);
        k.trigger = "tickets".to_owned();
        offs.push(("background run", k));
        let mut k = knobs_a(&fx);
        k.trigger = "created".to_owned();
        offs.push(("created trigger", k));
        let mut k = knobs_a(&fx);
        k.trigger = "helper".to_owned();
        offs.push(("helper trigger", k));
        for (label, k) in offs {
            let (registry, _) = build_only(&pool, &fx, &k).await;
            for name in NAMES {
                assert!(!registry.is_offered(name), "{label}: {name} hidden");
            }
        }
    })
    .await;
}

/// Case 10: the answer is always a person's decision —
/// prepare marks it mandatory and writes the card from
/// the captured request, approval or decline alike.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_respond_prepare_mandatory() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "prep").await;
        let run = nonce();
        sqlx::query(
            r#"INSERT INTO agent_connections (id, "requesterBotId", "targetBotId", status, "requestVersion", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'pending', 2, now(), now())"#,
        )
        .bind(format!("conn_prep_{run}"))
        .bind(&fx.bot_a)
        .bind(&fx.bot_b)
        .execute(&pool)
        .await
        .unwrap();
        let (registry, ctx) = build_only(&pool, &fx, &knobs_b(&fx)).await;
        let spec = registry.spec("respond_agent_connection").expect("spec");
        let prepare = spec.prepare.clone().expect("prepare wired");

        let prepared = prepare(
            Arc::clone(&ctx),
            PreparedCall::from_call(&call(
                "respond_agent_connection",
                json!({ "accept": true, "connection_id": "model-invented" }),
            )),
        )
        .await
        .expect("prepare settles");
        assert!(prepared.mandatory, "always a person's decision");
        assert_eq!(prepared.args["connection_id"], format!("conn_prep_{run}"));
        assert_eq!(prepared.args["connection_version"], 2);
        assert_eq!(prepared.args["requester_name"], "Alpha");
        assert_eq!(prepared.effect_request, prepared.args);
        let card = prepared.card.expect("card");
        assert_eq!(card.title, "Approve connection with “Alpha”?");
        assert_eq!(card.lines, ["Slack: addr-a"]);

        let prepared = prepare(
            Arc::clone(&ctx),
            PreparedCall::from_call(&call(
                "respond_agent_connection",
                json!({ "accept": false }),
            )),
        )
        .await
        .expect("prepare settles");
        assert_eq!(
            prepared.card.expect("card").title,
            "Decline connection with “Alpha”?"
        );

        // No pending request anywhere: the coded refusal.
        sqlx::query(r#"UPDATE agent_connections SET status = 'approved' WHERE "targetBotId" = $1"#)
            .bind(&fx.bot_b)
            .execute(&pool)
            .await
            .unwrap();
        let err = prepare(
            Arc::clone(&ctx),
            PreparedCall::from_call(&call(
                "respond_agent_connection",
                json!({ "accept": true }),
            )),
        )
        .await
        .expect_err("no pending refuses");
        match err {
            ToolError::Refused { code, message } => {
                assert_eq!(code, "no_pending_connection_request");
                assert_eq!(message, "no pending connection request");
            }
            other => panic!("expected coded refusal, got {other:?}"),
        }
    })
    .await;
}

/// Through the executor: connect, answer, message, and
/// the private-chat refusal.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_agent_tools_execute() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "exec").await;
        let (exec_a, _ctx_a) = make_executor(&pool, &fx, &knobs_a(&fx)).await;
        let out = exec_a
            .execute(call("connect_agent", json!({ "address": "addr-b" })))
            .await
            .unwrap();
        assert_eq!(out.value["status"], "pending", "{}", out.value);

        let (exec_b, _ctx_b) = make_executor(&pool, &fx, &knobs_b(&fx)).await;
        let out = exec_b
            .execute(call("respond_agent_connection", json!({ "accept": true })))
            .await
            .unwrap();
        assert_eq!(out.value["status"], "approved", "{}", out.value);

        let out = exec_a
            .execute(call(
                "message_agent",
                json!({ "address": "addr-b", "message": "hi beta" }),
            ))
            .await
            .unwrap();
        assert_eq!(out.value["ok"], true, "{}", out.value);
        assert!(
            out.value["note"]
                .as_str()
                .unwrap()
                .starts_with("Sent to Beta."),
            "{}",
            out.value
        );

        // Private member chat: the tool is not even
        // offered there (G2), so the executor refuses the
        // call outright and nothing leaves the chat.
        let mut k = knobs_a(&fx);
        k.private_member = Some(fx.user_a.clone());
        let (exec_p, _ctx_p) = make_executor(&pool, &fx, &k).await;
        let err = exec_p
            .execute(call(
                "message_agent",
                json!({ "address": "addr-b", "message": "must not leave" }),
            ))
            .await
            .expect_err("private chat hides the tool");
        match err {
            ToolError::Refused { code, .. } => assert_eq!(code, "tool_not_offered"),
            other => panic!("expected tool_not_offered, got {other:?}"),
        }
    })
    .await;
}
