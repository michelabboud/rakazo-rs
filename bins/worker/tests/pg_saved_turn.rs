//! TOOL-10 gated PG acceptance, db layer: saved-turn
//! load/save/drop/clear/retire and the steering claim.
//! (Plan cases 1, 8, 9 plus the TS-format round trip;
//! pure checkpoint/resume transforms land with steps 2–4.)

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_auth::content_rows::{ContentKeyRing, MasterKey};
use rakazo_db::run_turns::{
    TurnError, TurnState, checkpoint_key, clear_in, drop_turn, load, retire_in, save,
};
use rakazo_db::steering::{ClaimSteering, SteeringOrigin, claim};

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
    org: String,
    user: String,
    space: String,
    bot: String,
    thread: String,
    task: String,
    run_id: String,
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
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{}", fx.user)).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("sm_{}", fx.user)).bind(&fx.space).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#)
        .bind(&fx.bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "nextMessageSeq", "createdAt") VALUES ($1, $2, $3, $4, 1000, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.user)
        .execute(pool).await.unwrap();
    fx
}

async fn checkpoint_rows(pool: &PgPool, fx: &Fx) -> i64 {
    sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM external_effects WHERE "runId" = $1 AND kind = 'runtime_checkpoint'"#,
    )
    .bind(&fx.run_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Case 1: save under a lost lease errors and writes
/// nothing; a held lease round-trips and upserts; drop
/// with a plain request removes the row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_turn_save_load_drop_and_lease_loss() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "turnsave").await;

        let lost = save(&pool, None, &fx.run_id, &fx.space, "worker-test", 8, "blob-1").await;
        assert!(matches!(lost, Err(TurnError::LeaseExpired)), "{lost:?}");
        assert_eq!(checkpoint_rows(&pool, &fx).await, 0);
        assert_eq!(load(&pool, None, &fx.run_id, &fx.space).await.unwrap(), TurnState::default());

        save(&pool, None, &fx.run_id, &fx.space, "worker-test", 7, "blob-1").await.unwrap();
        let loaded = load(&pool, None, &fx.run_id, &fx.space).await.unwrap();
        assert_eq!(loaded.checkpoint.as_deref(), Some("blob-1"));
        assert!(loaded.intro_effects.is_empty());

        // The reserved row is the TS shape: JSON-string result.
        let row = sqlx::query(
            r#"SELECT "idempotencyKey" AS key, request, result FROM external_effects WHERE "runId" = $1"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.get::<String, _>("key"), checkpoint_key(&fx.run_id));
        assert_eq!(row.get::<Value, _>("request"), json!({}));
        assert_eq!(row.get::<Value, _>("result"), json!("blob-1"));

        save(&pool, None, &fx.run_id, &fx.space, "worker-test", 7, "blob-2").await.unwrap();
        assert_eq!(checkpoint_rows(&pool, &fx).await, 1, "upsert keeps one row");
        assert_eq!(
            load(&pool, None, &fx.run_id, &fx.space).await.unwrap().checkpoint.as_deref(),
            Some("blob-2")
        );

        let lost_drop = drop_turn(&pool, &fx.run_id, &fx.space, "someone-else", 7).await;
        assert!(matches!(lost_drop, Err(TurnError::LeaseExpired)));
        drop_turn(&pool, &fx.run_id, &fx.space, "worker-test", 7).await.unwrap();
        assert_eq!(checkpoint_rows(&pool, &fx).await, 0);
    })
    .await;
}

/// Case 1 (continued): a sealed text whose key belongs
/// to another space is an error on load, not "none".
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_turn_other_space_key_is_an_error() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "turnspace").await;
        let master = || MasterKey { id: "fixture".to_owned(), key: vec![7; 32] };
        let ring_a = Arc::new(ContentKeyRing::new(vec![master()]));
        ring_a.mint_space_key("key_a", &fx.space, 1);
        save(&pool, Some(&ring_a), &fx.run_id, &fx.space, "worker-test", 7, "sealed blob")
            .await
            .unwrap();

        let stored: Value = sqlx::query_scalar(
            r#"SELECT result FROM external_effects WHERE "runId" = $1"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let sealed_text = stored.as_str().expect("result is a JSON string");
        assert!(sealed_text.starts_with("rkz1:"), "sealed envelope stored: {sealed_text}");
        assert_ne!(sealed_text, "sealed blob");

        // Same key id registered under another space in a
        // second ring: loading against that space errors.
        let ring_b = Arc::new(ContentKeyRing::new(vec![master()]));
        ring_b.mint_space_key("key_a", "space_elsewhere", 1);
        let mismatched = load(&pool, Some(&ring_b), &fx.run_id, &fx.space).await;
        assert!(matches!(mismatched, Err(TurnError::SpaceMismatch)), "{mismatched:?}");

        // No ring at all cannot open a sealed text.
        let unopened = load(&pool, None, &fx.run_id, &fx.space).await;
        assert!(matches!(unopened, Err(TurnError::EncryptionUnavailable)), "{unopened:?}");

        let loaded = load(&pool, Some(&ring_a), &fx.run_id, &fx.space).await.unwrap();
        assert_eq!(loaded.checkpoint.as_deref(), Some("sealed blob"));
    })
    .await;
}

/// TS-written fixture: a reserved row in the checkout's
/// format loads, intro effects included; retire+drop
/// keeps the receipts when the result is nulled.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_turn_ts_fixture_and_retire_drop() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "turnts").await;
        // A pre-existing intro effect of another kind.
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "createdAt", "updatedAt")
               VALUES ('eff_intro', $1, $2, 'send_email', '["send_email","e1"]', 'completed', '{}'::jsonb, '{}'::jsonb, now(), now())"#,
        )
        .bind(&fx.space)
        .bind(&fx.run_id)
        .execute(&pool)
        .await
        .unwrap();

        let mut tx = pool.begin().await.unwrap();
        retire_in(&mut tx, &fx.run_id, &fx.space).await.unwrap();
        tx.commit().await.unwrap();
        let loaded = load(&pool, None, &fx.run_id, &fx.space).await.unwrap();
        assert_eq!(loaded.checkpoint, None);
        assert_eq!(loaded.intro_effects.len(), 1);
        assert_eq!(loaded.intro_effects[0].id, "eff_intro");
        assert_eq!(loaded.intro_effects[0].kind, "send_email");
        assert_eq!(loaded.intro_effects[0].idempotency_key, "[\"send_email\",\"e1\"]");

        // Save keeps the request; drop then nulls only result.
        save(&pool, None, &fx.run_id, &fx.space, "worker-test", 7, "later blob").await.unwrap();
        drop_turn(&pool, &fx.run_id, &fx.space, "worker-test", 7).await.unwrap();
        assert_eq!(checkpoint_rows(&pool, &fx).await, 1, "row survives with receipts");
        let loaded = load(&pool, None, &fx.run_id, &fx.space).await.unwrap();
        assert_eq!(loaded.checkpoint, None);
        assert_eq!(loaded.intro_effects.len(), 1);

        // Clear removes it inside the caller's transaction.
        let mut tx = pool.begin().await.unwrap();
        clear_in(&mut tx, std::slice::from_ref(&fx.run_id)).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(checkpoint_rows(&pool, &fx).await, 0);
        let surviving: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM external_effects WHERE "runId" = $1 AND kind = 'send_email'"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(surviving, 1, "other effect rows untouched");
    })
    .await;
}

async fn add_user_message(
    pool: &PgPool,
    fx: &Fx,
    tag: &str,
    seq: i32,
    author: &str,
    blocks: Value,
) -> String {
    let message_id = format!("msg_{tag}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "searchTokens", "createdAt")
           VALUES ($1, $2, $3, 'user', $4, $5, $6, '{}', now())"#,
    )
    .bind(&message_id)
    .bind(&fx.thread)
    .bind(seq)
    .bind(blocks)
    .bind(&fx.bot)
    .bind(author)
    .execute(pool)
    .await
    .unwrap();
    message_id
}

async fn add_steering(
    pool: &PgPool,
    fx: &Fx,
    tag: &str,
    message_id: &str,
    user_id: &str,
    origin_trigger: Option<&str>,
    addressed_run: Option<&str>,
) -> String {
    let id = format!("steer_{tag}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO steering_messages (id, "messageId", "botId", "userId", "runId", "originTrigger", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, now())"#,
    )
    .bind(&id)
    .bind(message_id)
    .bind(&fx.bot)
    .bind(user_id)
    .bind(addressed_run)
    .bind(origin_trigger)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn claim_now(
    pool: &PgPool,
    fx: &Fx,
    seen_ids: &[String],
) -> Result<Vec<rakazo_db::steering::ClaimedSteering>, rakazo_db::steering::SteeringError> {
    let mut tx = pool.begin().await.unwrap();
    let claimed = claim(
        &mut tx,
        None,
        &ClaimSteering {
            thread_id: &fx.thread,
            bot_id: &fx.bot,
            run_id: &fx.run_id,
            lease_owner: "worker-test",
            lease_fence: 7,
            seen_ids,
        },
    )
    .await;
    match claimed {
        Ok(rows) => {
            tx.commit().await.unwrap();
            Ok(rows)
        }
        Err(error) => Err(error),
    }
}

/// Case 8: steering — own pending joins, another person's
/// does not, addressed rows join, seen rows stay out, a
/// `created` run and a routine run take nothing, and the
/// claim event records ids with the message watermark.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_steering_claim_rules() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "steer").await;
        let other_user = format!("user_steer2_{}", nonce());
        sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
            .bind(&other_user).bind(format!("{other_user}@example.test")).execute(&pool).await.unwrap();

        let own_msg = add_user_message(&pool, &fx, "own", 1001, &fx.user, json!([{"kind": "text", "text": "also this"}])).await;
        let own_row = add_steering(&pool, &fx, "own", &own_msg, &fx.user, None, None).await;
        let other_msg = add_user_message(&pool, &fx, "other", 1002, &other_user, json!([{"kind": "text", "text": "not mine"}])).await;
        let _other_row = add_steering(&pool, &fx, "other", &other_msg, &other_user, None, None).await;
        let addressed_msg = add_user_message(&pool, &fx, "addr", 1003, &fx.user, json!([{"kind": "text", "text": "for you"}])).await;
        let addressed_row = add_steering(&pool, &fx, "addr", &addressed_msg, &fx.user, Some("messaging"), Some(&fx.run_id)).await;

        let claimed = claim_now(&pool, &fx, &[]).await.unwrap();
        let ids: Vec<&str> = claimed.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec![own_row.as_str(), addressed_row.as_str()], "own pending + addressed, in seq order");
        assert_eq!(claimed[0].text, "also this");
        assert_eq!(claimed[0].origin, SteeringOrigin::User);
        assert_eq!(claimed[1].origin, SteeringOrigin::User);

        let stamped: Option<String> = sqlx::query_scalar(r#"SELECT "runId" FROM steering_messages WHERE id = $1"#)
            .bind(&own_row)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stamped.as_deref(), Some(fx.run_id.as_str()));

        // The claim event carries the ids and watermark.
        let payload: Value = sqlx::query_scalar(
            r#"SELECT payload FROM events WHERE "threadId" = $1 AND type = 'run.steering.claimed'"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(payload["steeringIds"], json!([own_row, addressed_row]));
        assert_eq!(payload["nextMessageSeq"], json!(1000));

        // Seen ids are not claimed again.
        let again = claim_now(&pool, &fx, &[own_row.clone(), addressed_row.clone()]).await.unwrap();
        assert!(again.is_empty(), "seen rows stay out: {again:?}");

        // Trigger `created` takes nothing, even addressed rows.
        let created_msg = add_user_message(&pool, &fx, "created", 1004, &fx.user, json!([{"kind": "text", "text": "too early"}])).await;
        let created_row = add_steering(&pool, &fx, "created", &created_msg, &fx.user, None, Some(&fx.run_id)).await;
        sqlx::query("UPDATE runs SET trigger = 'created' WHERE id = $1")
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        assert!(claim_now(&pool, &fx, &[]).await.unwrap().is_empty());

        // A routine (non-conversational) run takes no pending rows.
        sqlx::query("UPDATE runs SET trigger = 'routine' WHERE id = $1")
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        let pending_msg = add_user_message(&pool, &fx, "pending", 1005, &fx.user, json!([{"kind": "text", "text": "wait for chat"}])).await;
        let pending_row = add_steering(&pool, &fx, "pending", &pending_msg, &fx.user, None, None).await;
        let routine_claimed = claim_now(&pool, &fx, &[]).await.unwrap();
        assert_eq!(
            routine_claimed.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec![own_row.as_str(), addressed_row.as_str(), created_row.as_str()],
            "routine takes only rows addressed to it (own + addressed + created), pending excluded"
        );
        let pending_run: Option<String> = sqlx::query_scalar(r#"SELECT "runId" FROM steering_messages WHERE id = $1"#)
            .bind(&pending_row)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(pending_run, None, "pending row stays for the chat continuation");
    })
    .await;
}

/// Case 8 (continued): a messaging channel run takes its
/// own channel's pending rows only — not another channel's
/// and not plain app rows.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_steering_channel_scoping() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "steerchan").await;
        let channel_block = |channel: &str, text: &str| {
            json!([{"kind": "channel_message", "channelId": channel, "provider": "telegram", "fromAddress": "111", "fromLabel": "Ana", "text": text}])
        };
        // The run's source message is a chan1 channel message.
        let source_id = add_user_message(&pool, &fx, "src", 1001, &fx.user, channel_block("chan1", "first")).await;
        sqlx::query("UPDATE runs SET trigger = 'messaging', \"sourceMessageId\" = $1 WHERE id = $2")
            .bind(&source_id).bind(&fx.run_id).execute(&pool).await.unwrap();

        let mine_msg = add_user_message(&pool, &fx, "mine", 1002, &fx.user, channel_block("chan1", "same channel")).await;
        let mine_row = add_steering(&pool, &fx, "mine", &mine_msg, &fx.user, Some("messaging"), None).await;
        let theirs_msg = add_user_message(&pool, &fx, "theirs", 1003, &fx.user, channel_block("chan2", "other channel")).await;
        add_steering(&pool, &fx, "theirs", &theirs_msg, &fx.user, Some("messaging"), None).await;
        let app_msg = add_user_message(&pool, &fx, "app", 1004, &fx.user, json!([{"kind": "text", "text": "app pending"}])).await;
        add_steering(&pool, &fx, "app", &app_msg, &fx.user, None, None).await;

        let claimed = claim_now(&pool, &fx, &[]).await.unwrap();
        assert_eq!(claimed.len(), 1, "only chan1 joins: {claimed:?}");
        assert_eq!(claimed[0].id, mine_row);
        assert_eq!(claimed[0].text, "[from Ana] same channel");
    })
    .await;
}

/// Case 9: two workers claim at once; each row is claimed
/// exactly once. The lease loser sees nothing, and the
/// winner re-claiming with the row in `seen` sees nothing
/// either; the stamp is written once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_steering_claimed_once_under_contention() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "steerrace").await;
        let msg = add_user_message(&pool, &fx, "race", 1001, &fx.user, json!([{"kind": "text", "text": "once only"}])).await;
        let row = add_steering(&pool, &fx, "race", &msg, &fx.user, None, None).await;

        let mut handles = Vec::new();
        for owner in ["worker-test", "worker-other"] {
            let pool = pool.clone();
            let thread = fx.thread.clone();
            let bot = fx.bot.clone();
            let run_id = fx.run_id.clone();
            handles.push(tokio::spawn(async move {
                let mut tx = pool.begin().await.unwrap();
                let claimed = claim(
                    &mut tx,
                    None,
                    &ClaimSteering {
                        thread_id: &thread,
                        bot_id: &bot,
                        run_id: &run_id,
                        lease_owner: owner,
                        lease_fence: 7,
                        seen_ids: &[],
                    },
                )
                .await
                .unwrap();
                tx.commit().await.unwrap();
                claimed.into_iter().map(|c| c.id).collect::<Vec<String>>()
            }));
        }
        let mut all = Vec::new();
        for handle in handles {
            all.extend(handle.await.unwrap());
        }
        assert_eq!(all, vec![row.clone()], "lease holder claims it, the loser nothing");

        let stamped_at: String = sqlx::query_scalar(r#"SELECT "claimedAt"::text FROM steering_messages WHERE id = $1"#)
            .bind(&row)
            .fetch_one(&pool)
            .await
            .unwrap();
        let again = claim_now(&pool, &fx, std::slice::from_ref(&row)).await.unwrap();
        assert!(again.is_empty(), "seen row not delivered twice");
        let restamped_at: String = sqlx::query_scalar(r#"SELECT "claimedAt"::text FROM steering_messages WHERE id = $1"#)
            .bind(&row)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stamped_at, restamped_at, "stamp written once");
    })
    .await;
}

/// Step 5 wiring: capture stash → save under lease →
/// reload into the next request; hand-back save +
/// canonical requeue with wake; drop clears the row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_turn_wiring_capture_save_requeue() {
    use std::collections::HashSet;
    use std::sync::Arc as StdArc;

    use rakazo_adapters::agent_runtime::AgentRunRequest;
    use rakazo_adapters::types::AbortSignal;
    use rakazo_worker::run_tools::context::{
        RunLease, RunScope, RunSource, RunToolScope,
    };
    use rakazo_worker::run_turn::TurnWiring;

    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "turnwire").await;
        let scope = RunToolScope {
            run: RunScope {
                run_id: fx.run_id.clone(),
                task_id: Some(fx.task.clone()),
                attempt_id: None,
                space_id: fx.space.clone(),
                organization_id: fx.org.clone(),
                bot_id: fx.bot.clone(),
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
        graphical_tools_allowed: false,
        in_computer_mode: false,
        page_browser_allowed: false,
        team_chat_broadcast: false,
        team_chat_links: false,
        team_chat_delete: false,
        email_inbox: false, email_send: false, email_claim: false,
        };

        let mut request = AgentRunRequest {
            run_id: fx.run_id.clone(),
            ..AgentRunRequest::default()
        };
        let wiring = TurnWiring::wire(
            &mut request,
            Some(pool.clone()),
            None,
            Some(&scope),
            None,
            AbortSignal::new(),
        )
        .await
        .unwrap();
        assert_eq!(request.turn_checkpoint, None);
        assert!(request.on_checkpoint.is_some());
        assert!(request.claim_steering.is_some());
        assert!(request.yield_signal.is_some());

        // Capture stash + save under the lease.
        let blob = "{\"version\":1,\"pendingToolCallId\":\"c1\"}".to_owned();
        let on_checkpoint = request.on_checkpoint.clone().unwrap();
        on_checkpoint(
            StdArc::new(move || blob.clone()),
            "c1".to_owned(),
        )
        .await;
        let missing = wiring.save_capture("nope").await;
        assert!(missing.is_err(), "unknown execution has no capture");
        wiring.save_capture("c1").await.unwrap();
        let loaded = load(&pool, None, &fx.run_id, &fx.space).await.unwrap();
        assert_eq!(
            loaded.checkpoint.as_deref(),
            Some("{\"version\":1,\"pendingToolCallId\":\"c1\"}")
        );

        // A fresh wiring loads it into the next request.
        let mut next_request = AgentRunRequest {
            run_id: fx.run_id.clone(),
            ..AgentRunRequest::default()
        };
        let _next_wiring = TurnWiring::wire(
            &mut next_request,
            Some(pool.clone()),
            None,
            Some(&scope),
            None,
            AbortSignal::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            next_request.turn_checkpoint.as_deref(),
            Some("{\"version\":1,\"pendingToolCallId\":\"c1\"}")
        );

        // Hand-back: save then canonical requeue + wake job.
        assert!(wiring
            .save_yield_checkpoint("{\"version\":1,\"pendingToolCallId\":\"\"}")
            .await);
        assert!(wiring.requeue_canonical().await);
        let run_row = sqlx::query(
            r#"SELECT status, "leaseOwner" AS owner FROM runs WHERE id = $1"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(run_row.get::<String, _>("status"), "queued");
        assert_eq!(run_row.get::<Option<String>, _>("owner"), None);
        let wakes: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM rakazo_jobs WHERE task = 'run.continue' AND key = $1"#,
        )
        .bind(format!("run:{}", fx.run_id))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(wakes, 1, "wake job enqueued once");

        // Drop clears the saved turn under the lease again:
        // re-lease the row first (drop fences on running+owner).
        sqlx::query(
            r#"UPDATE runs SET status = 'running', "leaseOwner" = 'worker-test', "leaseFence" = 7 WHERE id = $1"#,
        )
        .bind(&fx.run_id)
        .execute(&pool)
        .await
        .unwrap();
        wiring.drop_saved().await;
        assert_eq!(checkpoint_rows(&pool, &fx).await, 0);
    })
    .await;
}
