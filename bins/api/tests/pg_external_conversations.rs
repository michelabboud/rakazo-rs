#![allow(dead_code, clippy::too_many_arguments)]

//! MSG-26 gated PG acceptance: `externalConversations.*`
//! over Postgres through Misc2Store's PG dispatch —
//! access (E1), the CAS policy update (E2, E3, E7),
//! movable bot choices (E4), waiting asks and answer
//! (E5, E6), and the E8 list through
//! `space_navigation::channels`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_misc2::{Misc2Store, router_with_guard};
use rakazo_contracts::ids::Actor;
use rakazo_db::run_input::{PauseInput, RunLeaseRef, pause_run_in};

#[path = "../src/pg_test_schema.rs"]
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
    owner: String,
    other: String,
    admin: String,
    former: String,
    outsider: String,
    space: String,
    space2: String,
    bot_main: String,
    bot_a: String,
    bot_b: String,
    bot_archived: String,
    bot_other: String,
    bot_far: String,
    inst_owner: String,
    inst_other: String,
    conv: String,
    conv_archived: String,
    conv_other_ws: String,
    conv_opaque: String,
    thread: String,
    task: String,
    run_id: String,
    attempt_id: String,
    helper_run: String,
    pending_msg: String,
}

const P0: &str =
    r#"{"teamChatAmbientEnabled":false,"teamChatRules":"","automatedSenderPolicies":{}}"#;

async fn add_user(pool: &PgPool, user: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn add_member(pool: &PgPool, org: &str, user: &str, space: &str, role: &str) {
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("member_{user}")).bind(org).bind(user).bind(role).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, $4, $5, now())"#)
        .bind(format!("sm_{user}")).bind(space).bind(org).bind(user).bind(role).execute(pool).await.unwrap();
}

async fn add_bot(pool: &PgPool, id: &str, space: &str, user: &str, name: &str, archived: bool) {
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "archivedAt", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, 'blue', 'shared', CASE WHEN $5 THEN now() END, now(), now())"#)
        .bind(id).bind(space).bind(user).bind(name).bind(archived).execute(pool).await.unwrap();
}

async fn add_conv(
    pool: &PgPool,
    id: &str,
    fx: &Fx,
    workspace: &str,
    key: &str,
    bot: &str,
    display: Option<&str>,
) {
    let thread = format!("{id}_thread");
    sqlx::query(
        r#"INSERT INTO external_conversations
             (id, provider, "workspaceId", "externalKey", "conversationId", "displayName",
              "teamChatAmbientEnabled", "teamChatRules", "automatedSenderPolicies",
              "spaceId", "botId", "userId", "createdAt", "updatedAt")
           VALUES ($1, 'slack', $2, $3, $4, $5, false, '', '{}'::jsonb, $6, $7, $8, now(), now())"#,
    )
    .bind(id)
    .bind(workspace)
    .bind(key)
    .bind(format!("{id}_cid"))
    .bind(display)
    .bind(&fx.space)
    .bind(bot)
    .bind(&fx.owner)
    .execute(pool)
    .await
    .unwrap();
    // An outside thread's only owner is the conversation
    // (`threads_owner_chk`): exactly one owner column set.
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "externalConversationId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&thread)
    .bind(&fx.space)
    .bind(&fx.owner)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let m = |s: &str| format!("{s}_{tag}_{run}");
    let fx = Fx {
        org: m("org"),
        owner: m("owner"),
        other: m("other"),
        admin: m("admin"),
        former: m("former"),
        outsider: m("outsider"),
        space: m("space"),
        space2: m("space2"),
        bot_main: m("botmain"),
        bot_a: m("bota"),
        bot_b: m("botb"),
        bot_archived: m("botarch"),
        bot_other: m("botother"),
        bot_far: m("botfar"),
        inst_owner: m("instown"),
        inst_other: m("instother"),
        conv: m("conv"),
        conv_archived: m("convarch"),
        conv_other_ws: m("convows"),
        conv_opaque: m("convopaque"),
        thread: m("thread"),
        task: m("task"),
        run_id: m("run"),
        attempt_id: m("attempt"),
        helper_run: m("runhelp"),
        pending_msg: String::new(),
    };
    let fx = Fx {
        thread: format!("{}_thread", fx.conv),
        ..fx
    };
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    for user in [&fx.owner, &fx.other, &fx.admin, &fx.former, &fx.outsider] {
        add_user(pool, user).await;
    }
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S2')"#)
        .bind(&fx.space2)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    add_member(pool, &fx.org, &fx.owner, &fx.space, "member").await;
    add_member(pool, &fx.org, &fx.other, &fx.space, "member").await;
    add_member(pool, &fx.org, &fx.admin, &fx.space, "admin").await;
    add_member(pool, &fx.org, &fx.former, &fx.space, "member").await;
    sqlx::query(r#"DELETE FROM space_members WHERE "userId" = $1"#)
        .bind(&fx.former)
        .execute(pool)
        .await
        .unwrap();
    add_bot(pool, &fx.bot_main, &fx.space, &fx.owner, "Main", false).await;
    add_bot(pool, &fx.bot_a, &fx.space, &fx.owner, "Alpha", false).await;
    add_bot(pool, &fx.bot_b, &fx.space, &fx.owner, "Beta", false).await;
    add_bot(pool, &fx.bot_archived, &fx.space, &fx.owner, "Vault", true).await;
    add_bot(pool, &fx.bot_other, &fx.space, &fx.other, "OtherBot", false).await;
    add_bot(pool, &fx.bot_far, &fx.space2, &fx.owner, "FarBot", false).await;
    for (id, workspace, user) in [
        (&fx.inst_owner, "ws1", &fx.owner),
        (&fx.inst_other, "ws2", &fx.other),
    ] {
        sqlx::query(
            r#"INSERT INTO messaging_installations
                 (id, provider, "workspaceId", "workspaceName", ciphertext, "spaceId", "userId", "botId", "createdAt", "updatedAt")
               VALUES ($1, 'slack', $2, 'WS', 'sealed', $3, $4, $5, now(), now())"#,
        )
        .bind(id).bind(workspace).bind(&fx.space).bind(user).bind(&fx.bot_main).execute(pool).await.unwrap();
    }
    add_conv(
        pool,
        &fx.conv,
        &fx,
        "ws1",
        &format!("{}:C1", fx.inst_owner),
        &fx.bot_main,
        Some("General"),
    )
    .await;
    add_conv(
        pool,
        &fx.conv_archived,
        &fx,
        "ws1",
        &format!("{}:C2", fx.inst_owner),
        &fx.bot_archived,
        None,
    )
    .await;
    add_conv(
        pool,
        &fx.conv_other_ws,
        &fx,
        "ws2",
        &format!("{}:C9", fx.inst_other),
        &fx.bot_main,
        None,
    )
    .await;
    add_conv(
        pool,
        &fx.conv_opaque,
        &fx,
        "ws1",
        "C777",
        &fx.bot_main,
        None,
    )
    .await;
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot_main).bind(&fx.thread).bind(&fx.owner).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot_main).bind(&fx.thread).bind(&fx.task).bind(&fx.owner)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&fx.attempt_id).bind(&fx.run_id).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), 'user')"#)
        .bind(&fx.run_id).bind(&fx.bot_main).bind(&fx.thread).bind(&fx.task).bind(&fx.space).bind(&fx.owner)
        .execute(pool).await.unwrap();
    fx
}

fn actor(user: &str, space: &str) -> Actor {
    Actor {
        user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
        email: format!("{user}@example.test"),
        is_deployment_owner: false,
    }
}

fn store(pool: &PgPool) -> Misc2Store {
    Misc2Store::new_seeded().with_pg_pool(pool.clone())
}

async fn pause_card(pool: &PgPool, fx: &Fx, blocks: Vec<Value>) -> String {
    let mut tx = pool.begin().await.unwrap();
    pause_run_in(
        &mut tx,
        None,
        PauseInput {
            space_id: &fx.space,
            thread_id: &fx.thread,
            bot_id: &fx.bot_main,
            run_id: &fx.run_id,
            attempt_id: Some(&fx.attempt_id),
            lease: RunLeaseRef {
                owner: "worker-test",
                fence: 7,
            },
            blocks,
            offered_actions: None,
            request_thread_id: None,
        },
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    sqlx::query_scalar(
        r#"SELECT id FROM messages WHERE "threadId" = $1 AND role = 'bot' ORDER BY seq DESC LIMIT 1"#,
    )
    .bind(&fx.thread)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn add_message(
    pool: &PgPool,
    id: &str,
    thread: &str,
    seq: i32,
    bot: &str,
    run_id: Option<&str>,
    blocks: Value,
) {
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, "botId", "runId", blocks, "createdAt")
           VALUES ($1, $2, $3, 'bot', $4, $5, $6, now())"#,
    )
    .bind(id)
    .bind(thread)
    .bind(seq)
    .bind(bot)
    .bind(run_id)
    .bind(blocks)
    .execute(pool)
    .await
    .unwrap_or_else(|e| panic!("message {id}: {e}"));
}

fn ask_block(status: &str, text: &str) -> Value {
    json!([{"kind": "ask", "text": text, "status": status, "actions": [
        {"id": "choice-1", "label": "One"},
        {"id": "choice-2", "label": "Two"},
    ]}])
}

async fn stored_policy(pool: &PgPool, conv: &str) -> (bool, String, Value, String) {
    sqlx::query_as(
        r#"SELECT "teamChatAmbientEnabled", "teamChatRules", "automatedSenderPolicies", "botId"
           FROM external_conversations WHERE id = $1"#,
    )
    .bind(conv)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn policy_body(ambient: Option<bool>, rules: &str, policies: Value) -> Value {
    json!({
        "teamChatAmbientEnabled": ambient,
        "teamChatRules": rules,
        "automatedSenderPolicies": policies,
    })
}

async fn call(
    store: &Misc2Store,
    user: &str,
    space: &str,
    proc: &str,
    input: Value,
) -> Result<Value, (u16, String, String)> {
    let who = actor(user, space);
    store
        .dispatch_pg(&who, "externalConversations", proc, &input)
        .await
        .map_err(|e| (e.status, e.code.to_string(), e.message))
}

fn err_status(err: (u16, String, String)) -> u16 {
    err.0
}

/// E1/E4: movable choices; the same four doors shut for
/// member, admin, former member and outsider.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_ext_choices_and_access() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "extacc").await;
        let st = store(&pool);
        let id = |conv: &str| json!({ "externalConversationId": conv });

        // Owner on the movable channel: own unarchived bots
        // of the space, by name then id.
        let out = call(&st, &fx.owner, &fx.space, "botChoices", id(&fx.conv))
            .await
            .expect("owner choices");
        let got: Vec<(&str, &str)> = out
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["id"].as_str().unwrap(), c["name"].as_str().unwrap()))
            .collect();
        assert_eq!(
            got,
            vec![
                (fx.bot_a.as_str(), "Alpha"),
                (fx.bot_b.as_str(), "Beta"),
                (fx.bot_main.as_str(), "Main"),
            ]
        );

        // Another person's workspace, and an opaque key:
        // empty choices (E4).
        for conv in [&fx.conv_other_ws, &fx.conv_opaque] {
            let out = call(&st, &fx.owner, &fx.space, "botChoices", id(conv))
                .await
                .expect("choices");
            assert_eq!(out, json!([]), "{conv}");
        }

        // Nobody else decides: updatePolicy/asks/answer 404,
        // botChoices empty, nothing changes (E1).
        for user in [&fx.other, &fx.admin, &fx.former, &fx.outsider] {
            let upd = json!({
                "externalConversationId": fx.conv,
                "teamChatAmbientEnabled": true,
                "teamChatRules": "x",
                "automatedSenderPolicies": {},
            });
            let err = call(&st, user, &fx.space, "updatePolicy", upd)
                .await
                .expect_err("not owner");
            assert_eq!(err_status(err), 404, "{user}");
            let err = call(&st, user, &fx.space, "asks", id(&fx.conv))
                .await
                .expect_err("not owner");
            assert_eq!(err_status(err), 404, "{user}");
            let choices = call(&st, user, &fx.space, "botChoices", id(&fx.conv))
                .await
                .expect("choices for non-owner are empty");
            assert_eq!(choices, json!([]), "{user}");
        }
        // Another space entirely: also nothing.
        let err = call(&st, &fx.owner, &fx.space2, "asks", id(&fx.conv))
            .await
            .expect_err("other space");
        assert_eq!(err_status(err), 404);
        let (enabled, rules, policies, bot) = stored_policy(&pool, &fx.conv).await;
        assert!(!enabled && rules.is_empty() && policies == json!({}) && bot == fx.bot_main);
    })
    .await;
}

/// E2/E3/E7: the CAS write, limits, concurrent pair, and
/// the roster signal after a win.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_ext_update_policy() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "extupd").await;
        let st = store(&pool);

        // Roster listener before the winning write (E7).
        let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
            .await
            .unwrap();
        listener.listen("rakazo_events").await.unwrap();

        let p0: Value = serde_json::from_str(P0).unwrap();
        let upd = |previous: Value, bot: Option<&str>| {
            let mut body = policy_body(Some(true), "be nice", json!({}));
            body["externalConversationId"] = json!(fx.conv);
            body["previousPolicy"] = previous;
            if let Some(bot) = bot {
                body["botId"] = json!(bot);
            }
            body
        };

        // Limits (case 6): 400 each, nothing stored.
        let many: serde_json::Map<String, Value> = (0..51)
            .map(|i| {
                (
                    format!("sender-{i}"),
                    json!({"name": format!("S{i}"), "mode": "ignore"}),
                )
            })
            .collect();
        let err = call(
            &st,
            &fx.owner,
            &fx.space,
            "updatePolicy",
            upd(p0.clone(), None),
        )
        .await;
        assert!(err.is_ok(), "baseline previous is fine: {err:?}");
        let p1 = policy_body(Some(true), "be nice", json!({}));
        let with_prev = |body: Value| {
            let mut b = body;
            b["externalConversationId"] = json!(fx.conv);
            b["previousPolicy"] = p1.clone();
            b
        };
        let err = call(
            &st,
            &fx.owner,
            &fx.space,
            "updatePolicy",
            with_prev(policy_body(Some(true), "x", json!(many))),
        )
        .await
        .expect_err("51 policies");
        assert_eq!(err_status(err), 400);
        let err = call(
            &st,
            &fx.owner,
            &fx.space,
            "updatePolicy",
            with_prev(policy_body(
                Some(true),
                "x",
                json!({"s": {"name": "S", "mode": "rollup"}}),
            )),
        )
        .await
        .expect_err("rollup without hours");
        assert_eq!(err_status(err), 400);
        let err = call(
            &st,
            &fx.owner,
            &fx.space,
            "updatePolicy",
            with_prev(policy_body(
                Some(true),
                "x",
                json!({"s": {"name": "S", "mode": "rollup", "rollupHours": 721}}),
            )),
        )
        .await
        .expect_err("721 hours");
        assert_eq!(err_status(err), 400);
        let err = call(
            &st,
            &fx.owner,
            &fx.space,
            "updatePolicy",
            with_prev(policy_body(Some(true), &"r".repeat(4001), json!({}))),
        )
        .await
        .expect_err("4001 rules chars");
        assert_eq!(err_status(err), 400);
        let (enabled, rules, _, _) = stored_policy(&pool, &fx.conv).await;
        assert!(enabled && rules == "be nice", "only the baseline landed");

        // Stale previous: CONFLICT with the TS words (E2).
        let err = call(
            &st,
            &fx.owner,
            &fx.space,
            "updatePolicy",
            upd(p0.clone(), None),
        )
        .await
        .expect_err("stale previous");
        assert_eq!(err_status(err.clone()), 409);
        assert_eq!(err.2, "This conversation changed. Reload its settings.");

        // Missing conversation with previous: 404, not 409.
        let mut missing = upd(p1.clone(), None);
        missing["externalConversationId"] = json!("conv_missing_xyz");
        let err = call(&st, &fx.owner, &fx.space, "updatePolicy", missing)
            .await
            .expect_err("missing");
        assert_eq!(err_status(err), 404);

        // Equal previous with another key order wins (E2):
        // policies {} and field order shuffled serialize
        // differently but compare equal as JSON.
        let shuffled = json!({
            "automatedSenderPolicies": {},
            "teamChatRules": "be nice",
            "teamChatAmbientEnabled": true,
        });
        let out = call(
            &st,
            &fx.owner,
            &fx.space,
            "updatePolicy",
            upd(shuffled, Some(&fx.bot_b)),
        )
        .await
        .expect("reordered previous wins");
        assert_eq!(out["teamChatRules"], "be nice");
        let (_, _, _, bot) = stored_policy(&pool, &fx.conv).await;
        assert_eq!(bot, fx.bot_b, "botId set in the same statement (E3)");

        // botId outside the choices: 404 each (E3, E4).
        for bad in [&fx.bot_other, &fx.bot_archived, &fx.bot_far] {
            let err = call(
                &st,
                &fx.owner,
                &fx.space,
                "updatePolicy",
                upd(p1.clone(), Some(bad)),
            )
            .await
            .expect_err("bad botId");
            assert_eq!(err_status(err), 404, "{bad}");
        }

        // Roster signal for the space after the wins (E7).
        let want = format!("roster-space:{}", fx.space);
        let mut seen = false;
        while let Ok(Ok(note)) =
            tokio::time::timeout(std::time::Duration::from_secs(3), listener.recv()).await
        {
            if note.payload().contains(&want) {
                seen = true;
                break;
            }
        }
        assert!(seen, "roster signal for {want}");

        // Concurrent pair on one previous: exactly one wins (E2).
        let cur = policy_body(Some(false), "round two", json!({}));
        let body_a = {
            let mut b = cur.clone();
            b["externalConversationId"] = json!(fx.conv);
            b["previousPolicy"] = p1.clone();
            b
        };
        let body_b = body_a.clone();
        let (ra, rb) = tokio::join!(
            call(&st, &fx.owner, &fx.space, "updatePolicy", body_a),
            call(&st, &fx.owner, &fx.space, "updatePolicy", body_b),
        );
        let oks = [ra, rb].iter().filter(|r| r.is_ok()).count();
        assert_eq!(oks, 1, "exactly one concurrent update wins");
    })
    .await;
}

/// E5/E6: waiting asks across own and helper runs, the
/// answered and other-thread exclusions, and answering
/// through the channel door.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_ext_asks_and_answer() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "extask").await;
        let st = store(&pool);
        let run = nonce();

        // Own waiting run with a pending card (via the real
        // pause commit), an answered card on the same run,
        // and a helper run started from the pending message.
        let pending = pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "Pick one", "status": "pending", "actions": [
                {"id": "choice-1", "label": "One"},
                {"id": "choice-2", "label": "Two"},
            ]})],
        )
        .await;
        let answered_id = format!("msg_answered_{run}");
        add_message(
            &pool,
            &answered_id,
            &fx.thread,
            2,
            &fx.bot_main,
            Some(&fx.run_id),
            ask_block("answered", "Done?"),
        )
        .await;
        sqlx::query(
            r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "sourceMessageId", "leaseOwner", "leaseFence", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, $6, 'waiting_input', 'helper', $7, 'worker-test', 7, now(), now())"#,
        )
        .bind(&fx.helper_run)
        .bind(&fx.space)
        .bind(&fx.bot_main)
        .bind(format!("{}_thread", fx.conv_other_ws))
        .bind(&fx.task)
        .bind(&fx.owner)
        .bind(&pending)
        .execute(&pool)
        .await
        .unwrap();
        let helper_msg = format!("msg_helper_{run}");
        add_message(
            &pool,
            &helper_msg,
            &fx.thread,
            3,
            &fx.bot_main,
            Some(&fx.helper_run),
            ask_block("pending", "Helper?"),
        )
        .await;
        // Another thread's waiting card: never listed here.
        let other_run = format!("run_other_{run}");
        sqlx::query(
            r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, $6, 'waiting_input', 'user', 'worker-test', 7, now(), now())"#,
        )
        .bind(&other_run)
        .bind(&fx.space)
        .bind(&fx.bot_main)
        .bind(format!("{}_thread", fx.conv_other_ws))
        .bind(&fx.task)
        .bind(&fx.owner)
        .execute(&pool)
        .await
        .unwrap();
        add_message(
            &pool,
            &format!("msg_other_{run}"),
            &format!("{}_thread", fx.conv_other_ws),
            1,
            &fx.bot_main,
            Some(&other_run),
            ask_block("pending", "Elsewhere?"),
        )
        .await;

        let asks = call(
            &st,
            &fx.owner,
            &fx.space,
            "asks",
            json!({ "externalConversationId": fx.conv }),
        )
        .await
        .expect("owner asks");
        assert_eq!(asks["title"], "General");
        let ids: Vec<&str> = asks["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![pending.as_str(), helper_msg.as_str()]);

        // Answer through the channel door (E6): a member
        // gets 404 and the run stays waiting; the owner
        // lands the answer.
        let body = |message: &str| {
            json!({
                "externalConversationId": fx.conv,
                "runId": fx.run_id,
                "messageId": message,
                "answer": "choice-2",
            })
        };
        let err = call(&st, &fx.other, &fx.space, "answer", body(&pending))
            .await
            .expect_err("member cannot answer");
        assert_eq!(err_status(err), 404);
        let answer = call(&st, &fx.owner, &fx.space, "answer", body(&pending))
            .await
            .expect("owner answer");
        assert_eq!(answer["ok"], true);
        let status: String = sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
            .bind(&fx.run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "queued");
    })
    .await;
}

/// HTTP mouth: the asks route serves under the guard,
/// and signed out is 401 (E1).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_ext_asks_http() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "exthttp").await;
        let mut tokens = HashMap::new();
        tokens.insert(
            "owner-token".to_owned(),
            ActorContext {
                actor: actor(&fx.owner, &fx.space),
                session_id: Some("session_1".into()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
        let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
        let app = router_with_guard(
            Arc::new(Misc2Store::new_seeded().with_pg_pool(pool.clone())),
            guard,
        );
        let post = |token: Option<String>, body: Value| {
            let app = app.clone();
            let space = fx.space.clone();
            async move {
                let mut builder = Request::builder()
                    .method("POST")
                    .uri("/rpc/externalConversations/asks")
                    .header("content-type", "application/json")
                    .header("x-rakazo-space-id", space);
                if let Some(token) = token {
                    builder = builder.header("authorization", format!("Bearer {token}"));
                }
                let response = app
                    .oneshot(
                        builder
                            .body(Body::from(body.to_string()))
                            .expect("request builds"),
                    )
                    .await
                    .expect("router responds");
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("read body");
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                )
            }
        };
        let (status, body) = post(
            Some("owner-token".to_string()),
            json!({ "externalConversationId": fx.conv }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["title"], "General");
        let (status, _) = post(None, json!({ "externalConversationId": fx.conv })).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    })
    .await;
}

/// E8: the space list channel rows — archived bot gone,
/// sender placed by its newest row and named by its
/// oldest (the caller is `space_navigation::channels`).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_ext_list_channels() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "extlist").await;
        let run = nonce();
        // Newest message gives the preview.
        add_message(
            &pool,
            &format!("msg_latest_{run}"),
            &fx.thread,
            9,
            &fx.bot_main,
            None,
            json!([{"kind": "text", "text": "Ship it"}]),
        )
        .await;
        // Sender renamed inside the window: s1 newest at
        // t3 named "New", oldest at t1 named "Old"; s2 at t2.
        for (i, (sender, name, ts)) in [
            ("s1", "Old", "2026-01-01T00:00:00Z"),
            ("s2", "Peer", "2026-01-02T00:00:00Z"),
            ("s1", "New", "2026-01-03T00:00:00Z"),
        ]
        .iter()
        .enumerate()
        {
            sqlx::query(
                r#"INSERT INTO external_messages
                     (id, "externalConversationId", "providerEventId", "senderId", "senderName", "senderIsBot", content, "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, true, 'hi', $6::timestamp, $6::timestamp)"#,
            )
            .bind(format!("em_{run}_{i}"))
            .bind(&fx.conv)
            .bind(format!("ev_{run}_{i}"))
            .bind(sender)
            .bind(name)
            .bind(ts)
            .execute(&pool)
            .await
            .unwrap();
        }
        let mut conn = pool.acquire().await.unwrap();
        let rows = rakazo_db::space_navigation::channels(
            &mut conn,
            std::slice::from_ref(&fx.space),
            &fx.owner,
        )
        .await
        .unwrap();
        let ids: Vec<String> = rows.iter().map(|r| r.id.to_string()).collect();
        assert!(ids.contains(&fx.conv), "{ids:?}");
        assert!(
            !ids.contains(&fx.conv_archived),
            "archived bot's channel is gone: {ids:?}"
        );
        let conv = rows.iter().find(|r| r.id.to_string() == fx.conv).unwrap();
        assert_eq!(conv.preview, "Ship it");
        let senders: Vec<(&str, &str)> = conv
            .automated_senders
            .iter()
            .map(|s| (s.id.as_str(), s.name.as_str()))
            .collect();
        assert_eq!(senders, vec![("s1", "Old"), ("s2", "Peer")]);
    })
    .await;
}
