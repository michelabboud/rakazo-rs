//! TOOL-5 step 5 gated PG acceptance: the approval
//! answer branch (T5-22..T5-24) — allow/deny/always,
//! site and any-site standing rules, expired deny,
//! draft and instruction edits, forged answers.

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_core::approval_effect_key::approval_effect_key;
use rakazo_core::sites::url_site;
use rakazo_db::run_input::answer::{AnswerInput, CardBranch, answer_run_input};
use rakazo_db::run_input::approval_answers::ApprovalAnswers;
use rakazo_db::run_input::{PauseInput, RunLeaseRef, pause_run_in};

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
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

struct Fx {
    user: String,
    space: String,
    thread: String,
    run_id: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        user: format!("user_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
    };
    let org = format!("org_{tag}_{run}");
    let bot = format!("bot_{tag}_{run}");
    let task = format!("task_{tag}_{run}");
    let attempt = format!("attempt_{tag}_{run}");
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{}", fx.user)).bind(&org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("sm_{}", fx.user)).bind(&fx.space).bind(&org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#)
        .bind(&bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&bot).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&task).bind(&fx.space).bind(&bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&bot).bind(&fx.thread).bind(&task).bind(&fx.user)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&attempt).bind(&fx.run_id).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), 'user')"#)
        .bind(&fx.run_id).bind(&bot).bind(&fx.thread).bind(&task).bind(&fx.space).bind(&fx.user)
        .execute(pool).await.unwrap();
    fx
}

/// Insert the intended effect and pause the run onto
/// an approval card carrying `extra` block fields.
async fn seed_approval(
    pool: &PgPool,
    fx: &Fx,
    tag: &str,
    kind: &str,
    request: Value,
    batch_actions: Option<Value>,
    extra: Value,
) -> String {
    let effect_id = format!("effect_{tag}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO external_effects
             (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "batchActions", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'intended', $6, $7, now())"#,
    )
    .bind(&effect_id)
    .bind(&fx.space)
    .bind(&fx.run_id)
    .bind(kind)
    .bind(format!("{effect_id}-key"))
    .bind(&request)
    .bind(batch_actions)
    .execute(pool)
    .await
    .unwrap();
    let mut block = json!({
        "kind": "ask",
        "text": format!("Approve the {kind} call?"),
        "approvalEffectId": effect_id,
        "actions": [
            {"id": "allow", "label": "Allow once"},
            {"id": "always", "label": "Always allow"},
            {"id": "deny", "label": "Deny"},
        ],
    });
    if let (Some(block), Some(extra)) = (block.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            block.insert(key.clone(), value.clone());
        }
    }
    pause_card(pool, fx, block).await;
    effect_id
}

async fn pause_card(pool: &PgPool, fx: &Fx, block: Value) {
    let bot: String = sqlx::query_scalar(r#"SELECT "botId" FROM runs WHERE id = $1"#)
        .bind(&fx.run_id)
        .fetch_one(pool)
        .await
        .unwrap();
    let attempt: String = sqlx::query_scalar("SELECT id FROM attempts WHERE \"runId\" = $1")
        .bind(&fx.run_id)
        .fetch_one(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    pause_run_in(
        &mut tx,
        None,
        PauseInput {
            space_id: &fx.space,
            thread_id: &fx.thread,
            bot_id: &bot,
            run_id: &fx.run_id,
            attempt_id: Some(&attempt),
            lease: RunLeaseRef {
                owner: "worker-test",
                fence: 7,
            },
            blocks: vec![block],
            offered_actions: Some(vec![
                ("allow".to_owned(), "Allow once".to_owned()),
                ("always".to_owned(), "Always allow".to_owned()),
                ("deny".to_owned(), "Deny".to_owned()),
            ]),
            request_thread_id: None,
        },
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn answer(pool: &PgPool, fx: &Fx, message_id: &str, answer: &str, expired: bool) -> Option<rakazo_db::run_input::answer::Answered> {
    let branch = ApprovalAnswers;
    let branches: [&dyn CardBranch; 1] = [&branch];
    answer_run_input(
        pool,
        None,
        &branches,
        &AnswerInput {
            answer_message_id: None,
            space_id: &fx.space,
            thread_id: &fx.thread,
            run_id: &fx.run_id,
            message_id,
            answered_by: fx.user.clone(),
            answer: answer.to_owned(),
            client_nonce: None,
            login_fields: None,
            username: None,
            remember: None,
            dismiss: false,
            expired,
        },
    )
    .await
    .unwrap()
}

async fn card_message_id(pool: &PgPool, fx: &Fx) -> String {
    sqlx::query_scalar(
        r#"SELECT id FROM messages WHERE "threadId" = $1 AND "runId" = $2 AND role = 'bot' ORDER BY seq DESC LIMIT 1"#,
    )
    .bind(&fx.thread)
    .bind(&fx.run_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn effect_row(pool: &PgPool, effect_id: &str) -> (String, Value, Option<Value>, String) {
    let row = sqlx::query(
        r#"SELECT status, request, result, "idempotencyKey" AS key FROM external_effects WHERE id = $1"#,
    )
    .bind(effect_id)
    .fetch_one(pool)
    .await
    .unwrap();
    (
        row.get("status"),
        row.get("request"),
        row.get("result"),
        row.get("key"),
    )
}

async fn run_status(pool: &PgPool, fx: &Fx) -> String {
    sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
        .bind(&fx.run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn stored_card(pool: &PgPool, message_id: &str) -> Value {
    sqlx::query_scalar::<_, Value>("SELECT blocks FROM messages WHERE id = $1")
        .bind(message_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn rules(pool: &PgPool, fx: &Fx) -> Vec<(String, String, String)> {
    sqlx::query_as(
        r#"SELECT effect, "matchKind" AS kind, "matchValue" AS value
           FROM user_action_approval_rules WHERE "userId" = $1 ORDER BY "createdAt", id"#,
    )
    .bind(&fx.user)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_allow_decides_effect() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "allow").await;
        let effect = seed_approval(
            &pool,
            &fx,
            "allow",
            "send_email",
            json!({"to": "a@example.test", "body": "hi"}),
            None,
            json!({}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        let answered = answer(&pool, &fx, &message, "allow", false)
            .await
            .expect("allow answers the card");
        let (status, _, result, _) = effect_row(&pool, &effect).await;
        assert_eq!(status, "approved");
        assert!(result.is_none());
        assert_eq!(run_status(&pool, &fx).await, "queued");
        let audit = answered.audit.expect("approval audit note");
        assert_eq!(audit.decision, "allow");
        assert_eq!(audit.effect_kind, "send_email");
        assert_eq!(audit.effect_id, effect);
        let blocks = stored_card(&pool, &message).await;
        assert_eq!(blocks[0]["status"], "answered");
        assert_eq!(blocks[0]["answer"], "allow");
        assert!(rules(&pool, &fx).await.is_empty());
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_deny_decides_effect() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "deny").await;
        let effect = seed_approval(
            &pool,
            &fx,
            "deny",
            "send_email",
            json!({"to": "a@example.test"}),
            None,
            json!({}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        let answered = answer(&pool, &fx, &message, "deny", false)
            .await
            .expect("deny answers the card");
        let (status, _, result, _) = effect_row(&pool, &effect).await;
        assert_eq!(status, "denied");
        assert!(result.is_none(), "a plain deny stores no result");
        let audit = answered.audit.expect("approval audit note");
        assert_eq!(audit.decision, "deny");
        let blocks = stored_card(&pool, &message).await;
        assert_eq!(blocks[0]["answer"], "deny");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_expired_deny_carries_result() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "expired").await;
        let effect = seed_approval(
            &pool,
            &fx,
            "expired",
            "send_email",
            json!({"to": "a@example.test"}),
            None,
            json!({}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        answer(&pool, &fx, &message, "deny", true)
            .await
            .expect("expired deny answers the card");
        let (status, _, result, _) = effect_row(&pool, &effect).await;
        assert_eq!(status, "denied");
        let result = result.expect("expired deny stores the expired result");
        assert_eq!(result["expired"], true);
        assert!(result["error"]
            .as_str()
            .is_some_and(|text| text.contains("Nobody answered")));
        let blocks = stored_card(&pool, &message).await;
        assert_eq!(blocks[0]["expired"], true);
        assert_eq!(blocks[0]["answer"], "deny");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_unoffered_answer_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "unoffered").await;
        let effect = seed_approval(
            &pool,
            &fx,
            "unoffered",
            "send_email",
            json!({"to": "a@example.test"}),
            None,
            json!({}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        let answered = answer(&pool, &fx, &message, "maybe", false).await;
        assert!(answered.is_none());
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");
        let (status, _, _, _) = effect_row(&pool, &effect).await;
        assert_eq!(status, "intended");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_always_tool_saves_rule() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "alwtool").await;
        let effect = seed_approval(
            &pool,
            &fx,
            "alwtool",
            "send_email",
            json!({"to": "a@example.test"}),
            None,
            json!({}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        let answered = answer(&pool, &fx, &message, "always", false)
            .await
            .expect("always answers");
        let (status, _, _, _) = effect_row(&pool, &effect).await;
        assert_eq!(status, "approved");
        assert_eq!(rules(&pool, &fx).await, vec![(
            "always_allow".to_owned(),
            "tool".to_owned(),
            "send_email".to_owned()
        )]);
        let blocks = stored_card(&pool, &message).await;
        assert_eq!(blocks[0]["answer"], "always");
        assert_eq!(answered.audit.expect("audit").decision, "always");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_always_forged_downgrades_to_allow() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "forged").await;
        // place_call asks every time: no standing rule can
        // be saved, so the answer records as allow.
        let effect = seed_approval(
            &pool,
            &fx,
            "forged",
            "place_call",
            json!({"number": "+1"}),
            None,
            json!({}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        answer(&pool, &fx, &message, "always", false)
            .await
            .expect("forged always still answers once");
        let (status, _, _, _) = effect_row(&pool, &effect).await;
        assert_eq!(status, "approved");
        assert!(rules(&pool, &fx).await.is_empty());
        let blocks = stored_card(&pool, &message).await;
        assert_eq!(blocks[0]["answer"], "allow");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_always_site_saves_site_rule() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "alwsite").await;
        seed_approval(
            &pool,
            &fx,
            "alwsite",
            "web_fetch",
            json!({"url": "https://news.example.com/story"}),
            None,
            json!({}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        answer(&pool, &fx, &message, "always", false)
            .await
            .expect("always answers");
        let site = url_site("https://news.example.com/story").expect("site");
        assert_eq!(
            rules(&pool, &fx).await,
            vec![("always_allow".to_owned(), "site".to_owned(), site)]
        );
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_always_any_site_saves_wildcard() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "anywsite").await;
        seed_approval(
            &pool,
            &fx,
            "anywsite",
            "web_fetch",
            json!({"url": "https://example.com/story"}),
            None,
            json!({"anySite": true}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        let answered = answer(&pool, &fx, &message, "always_any_site", false)
            .await
            .expect("any-site answer answers");
        assert_eq!(
            rules(&pool, &fx).await,
            vec![("always_allow".to_owned(), "site".to_owned(), "*".to_owned())]
        );
        let blocks = stored_card(&pool, &message).await;
        assert_eq!(blocks[0]["answer"], "always");
        // The audit tells an every-site grant from one site's.
        assert_eq!(answered.audit.expect("audit").decision, "always_any_site");
    }).await;
}

fn email_draft() -> Value {
    json!({
        "source": "send_email",
        "values": {"kind": "email", "to": "a@example.test", "subject": "Draft", "body": "old body"},
        "keys": {"to": "to", "subject": "subject", "body": "body"},
    })
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_draft_edit_rewrites_request() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "draft").await;
        let effect = seed_approval(
            &pool,
            &fx,
            "draft",
            "send_email",
            json!({"to": "a@example.test", "subject": "Draft", "body": "old body", "keep": 1}),
            None,
            json!({"outgoingDraft": email_draft()}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        let edited = json!({"outgoingDraft": {"kind": "email", "to": "b@example.test", "subject": "Sent", "body": "new body"}});
        answer(&pool, &fx, &message, &edited.to_string(), false)
            .await
            .expect("draft edit answers");
        let (status, request, _, _) = effect_row(&pool, &effect).await;
        assert_eq!(status, "approved");
        assert_eq!(request["to"], "b@example.test");
        assert_eq!(request["subject"], "Sent");
        assert_eq!(request["body"], "new body");
        assert_eq!(request["keep"], 1);
        let blocks = stored_card(&pool, &message).await;
        assert_eq!(blocks[0]["answer"], "allow");
        assert_eq!(blocks[0]["outgoingDraft"]["values"]["to"], "b@example.test");
        assert_eq!(blocks[0]["outgoingDraft"]["values"]["body"], "new body");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_draft_edit_against_changed_request_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "draftbad").await;
        // The stored request no longer matches the card.
        let effect = seed_approval(
            &pool,
            &fx,
            "draftbad",
            "send_email",
            json!({"to": "a@example.test", "subject": "Draft", "body": "someone else wrote this"}),
            None,
            json!({"outgoingDraft": email_draft()}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        let edited = json!({"outgoingDraft": {"kind": "email", "to": "a@example.test", "subject": "Draft", "body": "new body"}});
        let answered = answer(&pool, &fx, &message, &edited.to_string(), false).await;
        assert!(answered.is_none());
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");
        let (status, request, _, _) = effect_row(&pool, &effect).await;
        assert_eq!(status, "intended");
        assert_eq!(request["body"], "someone else wrote this");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_instruction_edit_rewrites_request_and_key() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "instr").await;
        let bot: String = sqlx::query_scalar(r#"SELECT "botId" FROM runs WHERE id = $1"#)
            .bind(&fx.run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let effect = seed_approval(
            &pool,
            &fx,
            "instr",
            "update_bot",
            json!({"instructions": "line one\nline two", "other": true}),
            None,
            json!({
                "instructionUpdate": {
                    "botId": bot,
                    "before": "line one\nline two",
                    "after": "line one\nline two",
                }
            }),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        let edited = json!({"instructions": "line one\nline changed"}).to_string();
        answer(&pool, &fx, &message, &edited, false)
            .await
            .expect("instruction edit answers");
        let (status, request, _, key) = effect_row(&pool, &effect).await;
        assert_eq!(status, "approved");
        assert_eq!(request["instructions"], "line one\nline changed");
        assert_eq!(request["other"], true);
        let expected_key = approval_effect_key(&fx.run_id, "update_bot", &request).unwrap();
        assert_eq!(key, expected_key);
        let blocks = stored_card(&pool, &message).await;
        assert_eq!(blocks[0]["answer"], "allow");
        assert_eq!(
            blocks[0]["instructionUpdate"]["after"],
            "line one\nline changed"
        );
        let detail = blocks[0]["detail"].as_str().expect("detail diff");
        assert!(detail.contains("- line two"), "removed line shown: {detail}");
        assert!(detail.contains("+ line changed"), "added line shown: {detail}");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_instruction_too_long_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "instrlong").await;
        let bot: String = sqlx::query_scalar(r#"SELECT "botId" FROM runs WHERE id = $1"#)
            .bind(&fx.run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let effect = seed_approval(
            &pool,
            &fx,
            "instrlong",
            "update_bot",
            json!({"instructions": "short"}),
            None,
            json!({"instructionUpdate": {"botId": bot, "before": "short", "after": "short"}}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        let edited = json!({"instructions": "x".repeat(20_001)}).to_string();
        let answered = answer(&pool, &fx, &message, &edited, false).await;
        assert!(answered.is_none());
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");
        let (status, _, _, _) = effect_row(&pool, &effect).await;
        assert_eq!(status, "intended");
    }).await;
}

async fn seed_shared_server(pool: &PgPool, fx: &Fx, revision: i64) -> String {
    let org: String = sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
        .bind(&fx.space)
        .fetch_one(pool)
        .await
        .unwrap();
    let id = format!("conn_{}", nonce());
    sqlx::query(
        r#"INSERT INTO mcp_servers (id, slug, name, transport, "organizationId", revision, "updatedAt")
           VALUES ($1, $1, 'Shared', 'http', $2, $3, now())"#,
    )
    .bind(&id)
    .bind(&org)
    .bind(revision)
    .execute(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_batch_scoped_saves_connection_rule() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "batch").await;
        let conn = seed_shared_server(&pool, &fx, 3).await;
        let batch = json!([{
            "connectionId": conn,
            "connectionRevision": 3,
            "path": "tools/send",
            "connectionName": "Shared",
        }, "other_tool"]);
        seed_approval(
            &pool,
            &fx,
            "batch",
            "connector_batch",
            json!({"items": []}),
            Some(batch),
            json!({}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        answer(&pool, &fx, &message, "always", false)
            .await
            .expect("batch always answers");
        let saved = rules(&pool, &fx).await;
        assert_eq!(saved.len(), 1, "only the scoped action survives: {saved:?}");
        assert_eq!(saved[0].0, "always_allow");
        assert_eq!(saved[0].1, "connection_tool");
        let parsed = rakazo_contracts::approval_rule_value::parse_connection_tool_rule_value(&saved[0].2)
            .expect("stored rule value parses");
        assert_eq!(parsed.connection_id.as_str(), conn);
        assert_eq!(parsed.connection_revision, Some(3));
        assert_eq!(parsed.path, "tools/send");
        let blocks = stored_card(&pool, &message).await;
        assert_eq!(blocks[0]["answer"], "always");
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_approval_batch_stale_revision_downgrades() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "batchstale").await;
        let conn = seed_shared_server(&pool, &fx, 4).await;
        let batch = json!([{
            "connectionId": conn,
            "connectionRevision": 3,
            "path": "tools/send",
            "connectionName": "Shared",
        }]);
        seed_approval(
            &pool,
            &fx,
            "batchstale",
            "connector_batch",
            json!({"items": []}),
            Some(batch),
            json!({}),
        )
        .await;
        let message = card_message_id(&pool, &fx).await;
        answer(&pool, &fx, &message, "always", false)
            .await
            .expect("stale batch always answers once");
        assert!(rules(&pool, &fx).await.is_empty());
        let blocks = stored_card(&pool, &message).await;
        assert_eq!(blocks[0]["answer"], "allow");
    }).await;
}
