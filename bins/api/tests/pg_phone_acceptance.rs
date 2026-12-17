//! ACC-16 gated PG acceptance: paired-phone grants, claim and
//! answer against a run's effect, expiry settlement, and the
//! run-side record (`start`). Tests 10-11 (the bot tool) wait
//! for TOOL-1/TOOL-5 in main, per the plan's build step 5.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_contracts::devices::DeviceActionId;
use rakazo_db::device_invocations::{InvocationLease, InvocationRun, expire, start};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-phone-acceptance-secret!";
const ENCRYPTION_KEY: &str = "test-encryption-key-for-phone-tests";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// SAFETY: gated tests own the process env; set before routers build.
unsafe fn set_env() {
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
        std::env::set_var("BETTER_AUTH_SECRET", SECRET);
        std::env::set_var("ENCRYPTION_KEY", ENCRYPTION_KEY);
    }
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

async fn serve(url: &str, pool: &PgPool) -> String {
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env() };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = rakazo_api::app::AppState {
        database_url: Some(url.to_owned()),
        pool: Some(pool.clone()),
        device_hub: None,
        paired_computers: None,
    };
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

struct Account {
    user_id: String,
    cookie: String,
}

async fn signup(client: &reqwest::Client, base: &str, email: &str) -> Account {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({ "email": email, "password": "correct horse battery", "name": "Phone User" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-up over PG");
    let body = res.json::<Value>().await.unwrap();
    Account {
        user_id: body["user"]["id"].as_str().unwrap().to_owned(),
        cookie: format!(
            "better-auth.session_token={}",
            body["token"].as_str().unwrap()
        ),
    }
}

async fn sign_in(client: &reqwest::Client, base: &str, email: &str) -> String {
    let res = client
        .post(format!("{base}/api/auth/sign-in/email"))
        .json(&json!({ "email": email, "password": "correct horse battery" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-in over PG");
    let body = res.json::<Value>().await.unwrap();
    format!(
        "better-auth.session_token={}",
        body["token"].as_str().unwrap()
    )
}

async fn pair_phone(client: &reqwest::Client, base: &str, cookie: &str) -> (String, String) {
    let res = client
        .post(format!("{base}/api/devices/pair"))
        .header("cookie", cookie)
        .json(&json!({ "name": "Pixel", "platform": "android" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201, "pair phone over PG");
    let body = res.json::<Value>().await.unwrap();
    (
        body["deviceId"].as_str().unwrap().to_owned(),
        body["token"].as_str().unwrap().to_owned(),
    )
}

async fn rpc(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    path: &str,
    body: Value,
) -> (u16, Value) {
    let resp = client
        .post(format!("{base}{path}"))
        .header("cookie", cookie)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let value = resp.json::<Value>().await.unwrap_or(Value::Null);
    (status, value)
}

struct Fixture {
    base: String,
    email: String,
    user_id: String,
    cookie: String,
    space_id: String,
    bot_id: String,
    thread_id: String,
    device_id: String,
    device_token: String,
}

async fn fixture(url: &str, pool: &PgPool, tag: &str) -> Fixture {
    let base = serve(url, pool).await;
    let client = reqwest::Client::new();
    let run = nonce();
    let email = format!("phone{tag}-{run}@example.com");
    let account = signup(&client, &base, &email).await;
    let space_id = format!("space_{}", account.user_id);
    let (device_id, device_token) = pair_phone(&client, &base, &account.cookie).await;
    let (status, created) = rpc(
        &client,
        &base,
        &account.cookie,
        "/rpc/bots/create",
        json!({"json": {"name": "Phone Bot", "instructions": "look things up"}}),
    )
    .await;
    assert_eq!(status, 200, "bots.create: {created}");
    let bot_id = created["json"]["id"].as_str().unwrap().to_owned();
    let thread_id: String = sqlx::query_scalar(r#"SELECT "id" FROM "threads" WHERE "botId" = $1"#)
        .bind(&bot_id)
        .fetch_one(pool)
        .await
        .unwrap();
    Fixture {
        base,
        email,
        user_id: account.user_id,
        cookie: account.cookie,
        space_id,
        bot_id,
        thread_id,
        device_id,
        device_token,
    }
}

async fn seed_run_effect(pool: &PgPool, fx: &Fixture, run_id: &str, effect_id: &str) {
    let task_id = format!("task-{run_id}");
    sqlx::query(
        r#"INSERT INTO "tasks"
           ("id", "spaceId", "threadId", "botId", "userId", "status", "prompt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'running', 'phone fixture task', now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&task_id)
    .bind(&fx.space_id)
    .bind(&fx.thread_id)
    .bind(&fx.bot_id)
    .bind(&fx.user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "runs"
           ("id", "spaceId", "botId", "threadId", "taskId", "userId",
            "status", "trigger", "leaseFence", "leaseOwner", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'running', 'chat_turn', 7, 'worker-a', now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(run_id)
    .bind(&fx.space_id)
    .bind(&fx.bot_id)
    .bind(&fx.thread_id)
    .bind(&task_id)
    .bind(&fx.user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO external_effects
           (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'phone_app_usage', $4, 'executing', '{}'::jsonb, now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(effect_id)
    .bind(&fx.space_id)
    .bind(run_id)
    .bind(format!("idem-{effect_id}"))
    .execute(pool)
    .await
    .unwrap();
}

async fn start_invocation(
    pool: &PgPool,
    fx: &Fixture,
    run_id: &str,
    effect_id: &str,
    input: Value,
) -> Option<rakazo_db::device_invocations::Waiting> {
    start(
        pool,
        &InvocationRun {
            id: run_id.to_string(),
            user_id: fx.user_id.clone(),
            space_id: fx.space_id.clone(),
        },
        &InvocationLease {
            fence: 7,
            owner: Some("worker-a".to_string()),
        },
        effect_id,
        &fx.device_id,
        DeviceActionId::AppUsageToday,
        &input,
    )
    .await
    .unwrap()
}

async fn grant(client: &reqwest::Client, fx: &Fixture, granted: bool) -> (u16, Value) {
    rpc(
        client,
        &fx.base,
        &fx.cookie,
        "/rpc/devices/grant",
        json!({"json": {"deviceToken": fx.device_token, "action": "app_usage.today", "granted": granted}}),
    )
    .await
}

async fn claim_rpc(
    client: &reqwest::Client,
    fx: &Fixture,
    token: &str,
    cookie: &str,
) -> (u16, Value) {
    rpc(
        client,
        &fx.base,
        cookie,
        "/rpc/devices/claim",
        json!({"json": {"deviceToken": token}}),
    )
    .await
}

async fn result_rpc(
    client: &reqwest::Client,
    fx: &Fixture,
    token: &str,
    cookie: &str,
    invocation_id: &str,
    result: Value,
) -> (u16, Value) {
    rpc(
        client,
        &fx.base,
        cookie,
        "/rpc/devices/result",
        json!({"json": {"deviceToken": token, "invocationId": invocation_id, "result": result}}),
    )
    .await
}

fn ok_result() -> Value {
    json!({
        "status": "ok",
        "from": "2026-12-02T00:00:00+01:00",
        "to": "2026-12-02T15:00:00+01:00",
        "timeZone": "Europe/Paris",
        "apps": [{ "name": "Chat", "packageName": "com.example.chat", "foregroundMs": 1800000 }]
    })
}

async fn effect_row(pool: &PgPool, effect_id: &str) -> (String, Option<Value>) {
    let row = sqlx::query(r#"SELECT status, result FROM external_effects WHERE id = $1"#)
        .bind(effect_id)
        .fetch_one(pool)
        .await
        .unwrap();
    use sqlx::Row;
    (
        row.try_get("status").unwrap(),
        row.try_get("result").unwrap(),
    )
}

async fn invocation_phase(pool: &PgPool, invocation_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT phase FROM device_invocations WHERE id = $1"#)
        .bind(invocation_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn event_count(pool: &PgPool, user_id: &str, kind: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT COUNT(*) FROM security_events WHERE "userId" = $1 AND type = $2"#)
        .bind(user_id)
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn until_db<F>(label: &str, mut check: impl FnMut() -> F)
where
    F: std::future::Future<Output = bool>,
{
    for _ in 0..600 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {label}");
}

/// Test 1: grant, claim, answer (D2, D3, W1, W4): the effect
/// completes with the literal result, the backup job is gone,
/// one signal fires, and the grant survives a restart.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_phone_grant_claim_answer() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "1").await;
        let client = reqwest::Client::new();

        let (status, reply) = rpc(
            &client,
            &fx.base,
            &fx.cookie,
            "/rpc/devices/phone",
            json!({"json": {"deviceToken": fx.device_token}}),
        )
        .await;
        assert_eq!(status, 200, "phone state: {reply}");
        assert_eq!(reply["json"]["paired"], true);
        assert_eq!(reply["json"]["grants"], json!([]));

        let (status, reply) = grant(&client, &fx, true).await;
        assert_eq!(status, 200, "grant: {reply}");
        assert_eq!(reply["json"]["grants"], json!(["app_usage.today"]));
        assert_eq!(event_count(&pool, &fx.user_id, "device.granted").await, 1);

        seed_run_effect(&pool, &fx, "run_phone1", "effect_phone1").await;
        let waiting = start_invocation(
            &pool,
            &fx,
            "run_phone1",
            "effect_phone1",
            json!({ "app": "Chat" }),
        )
        .await
        .expect("invocation started");
        let job_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM public.rakazo_jobs WHERE key = $1")
                .bind(format!("device.invocation-expire:{}", waiting.id))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(job_count, 1, "backup job enqueued");

        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let seen2 = seen.clone();
            let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
                .await
                .unwrap();
            listener.listen("rakazo_events").await.unwrap();
            tokio::spawn(async move {
                while let Ok(notification) = listener.recv().await {
                    if let Ok(value) = serde_json::from_str::<Value>(notification.payload()) {
                        seen2.lock().unwrap().push(value);
                    }
                }
            });
        }

        let (status, reply) = claim_rpc(&client, &fx, &fx.device_token, &fx.cookie).await;
        assert_eq!(status, 200, "claim: {reply}");
        let work = reply["json"]["work"].as_array().unwrap().clone();
        assert_eq!(work.len(), 1, "one claimed: {reply}");
        assert_eq!(work[0]["invocationId"], waiting.id);
        assert_eq!(work[0]["action"], "app_usage.today");
        assert_eq!(work[0]["actionVersion"], 1);
        assert_eq!(work[0]["input"], json!({ "app": "Chat" }));
        assert!(
            work[0]["deadline"].as_str().unwrap().ends_with('Z'),
            "deadline iso: {work:?}"
        );

        let (status, reply) = claim_rpc(&client, &fx, &fx.device_token, &fx.cookie).await;
        assert_eq!(status, 200, "second claim: {reply}");
        assert_eq!(reply["json"]["work"], json!([]), "second claim empty");

        let (status, reply) = result_rpc(
            &client,
            &fx,
            &fx.device_token,
            &fx.cookie,
            &waiting.id,
            ok_result(),
        )
        .await;
        assert_eq!(status, 200, "result: {reply}");
        assert_eq!(reply["json"]["accepted"], true);

        let (status, result) = effect_row(&pool, "effect_phone1").await;
        assert_eq!(status, "completed");
        assert_eq!(result, Some(ok_result()), "effect keeps the literal result");
        assert_eq!(invocation_phase(&pool, &waiting.id).await, "succeeded");
        let job_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM public.rakazo_jobs WHERE key = $1")
                .bind(format!("device.invocation-expire:{}", waiting.id))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(job_count, 0, "backup job removed");

        until_db("deviceWork signal", || async {
            seen.lock().unwrap().iter().any(|value| {
                value["topic"] == format!("space-changes:device-invocation:{}", waiting.id)
                    && value["payload"] == "deviceWork"
            })
        })
        .await;

        // Restart: a fresh process still sees the grant.
        let base2 = serve(&url, &pool).await;
        let (status, reply) = rpc(
            &client,
            &base2,
            &fx.cookie,
            "/rpc/devices/phone",
            json!({"json": {"deviceToken": fx.device_token}}),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(reply["json"]["grants"], json!(["app_usage.today"]));
    })
    .await;
}

/// Test 2: the same person's other sign-in is not paired (D1):
/// empty state, empty work, refused answer.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_phone_wrong_session_is_not_paired() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "2").await;
        let client = reqwest::Client::new();
        let (status, _) = grant(&client, &fx, true).await;
        assert_eq!(status, 200);
        seed_run_effect(&pool, &fx, "run_phone2", "effect_phone2").await;
        let waiting = start_invocation(&pool, &fx, "run_phone2", "effect_phone2", json!({}))
            .await
            .expect("invocation started");
        let (_status, reply) = claim_rpc(&client, &fx, &fx.device_token, &fx.cookie).await;
        assert_eq!(reply["json"]["work"].as_array().unwrap().len(), 1);

        let cookie2 = sign_in(&client, &fx.base, &fx.email).await;
        let (status, reply) = rpc(
            &client,
            &fx.base,
            &cookie2,
            "/rpc/devices/phone",
            json!({"json": {"deviceToken": fx.device_token}}),
        )
        .await;
        assert_eq!(status, 200, "phone other session: {reply}");
        assert_eq!(reply["json"]["paired"], false, "other sign-in not paired");
        assert_eq!(reply["json"]["grants"], json!([]));
        let (_, reply) = claim_rpc(&client, &fx, &fx.device_token, &cookie2).await;
        assert_eq!(
            reply["json"]["work"],
            json!([]),
            "no work for other sign-in"
        );
        let (_, reply) = result_rpc(
            &client,
            &fx,
            &fx.device_token,
            &cookie2,
            &waiting.id,
            ok_result(),
        )
        .await;
        assert_eq!(reply["json"]["accepted"], false, "answer refused");
        assert_eq!(invocation_phase(&pool, &waiting.id).await, "claimed");
    })
    .await;
}

/// Test 3: two claims at once never double-deliver; nine rows
/// claim eight first (W1).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_phone_claims_never_double_deliver() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "3").await;
        let client = reqwest::Client::new();
        let (status, _) = grant(&client, &fx, true).await;
        assert_eq!(status, 200);

        let mut ids = Vec::new();
        for n in 0..9 {
            let run_id = format!("run_phone3_{n}");
            let effect_id = format!("effect_phone3_{n}");
            seed_run_effect(&pool, &fx, &run_id, &effect_id).await;
            let waiting = start_invocation(&pool, &fx, &run_id, &effect_id, json!({}))
                .await
                .expect("invocation started");
            ids.push(waiting.id);
        }

        let client2 = client.clone();
        let fx2_token = fx.device_token.clone();
        let fx2_cookie = fx.cookie.clone();
        let fx2_base = fx.base.clone();
        let claim2 = async move {
            let resp = client2
                .post(format!("{fx2_base}/rpc/devices/claim"))
                .header("cookie", &fx2_cookie)
                .json(&json!({"json": {"deviceToken": fx2_token}}))
                .send()
                .await
                .unwrap();
            resp.json::<Value>().await.unwrap()
        };
        let (first, second) = tokio::join!(
            claim_rpc(&client, &fx, &fx.device_token, &fx.cookie),
            claim2,
        );
        let collect = |reply: &Value| -> Vec<String> {
            reply["json"]["work"]
                .as_array()
                .unwrap()
                .iter()
                .map(|w| w["invocationId"].as_str().unwrap().to_string())
                .collect()
        };
        let mut a = collect(&first.1);
        let mut b = collect(&second);
        let mut all: Vec<String> = a.iter().chain(b.iter()).cloned().collect();
        all.sort();
        let mut expected = ids.clone();
        a.sort();
        b.sort();
        assert!(
            a.iter().all(|id| !b.contains(id)),
            "no row in both answers: {a:?} {b:?}"
        );
        assert_eq!(all.len(), 9, "all nine claimed across both: {a:?} {b:?}");
        expected.sort();
        assert_eq!(all, expected);
    })
    .await;
}

/// Test 4: grant removed after the claim refuses the answer;
/// the row settles `uncertain` at expiry (W3, R4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_phone_grant_removed_refuses_answer() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "4").await;
        let client = reqwest::Client::new();
        let (status, _) = grant(&client, &fx, true).await;
        assert_eq!(status, 200);
        seed_run_effect(&pool, &fx, "run_phone4", "effect_phone4").await;
        let waiting = start_invocation(&pool, &fx, "run_phone4", "effect_phone4", json!({}))
            .await
            .expect("invocation started");
        let (_, reply) = claim_rpc(&client, &fx, &fx.device_token, &fx.cookie).await;
        assert_eq!(reply["json"]["work"].as_array().unwrap().len(), 1);

        let (status, _) = grant(&client, &fx, false).await;
        assert_eq!(status, 200);
        let (status, reply) = result_rpc(
            &client,
            &fx,
            &fx.device_token,
            &fx.cookie,
            &waiting.id,
            ok_result(),
        )
        .await;
        assert_eq!(reply["json"]["accepted"], false, "revoked grant: {status}");
        assert_eq!(invocation_phase(&pool, &waiting.id).await, "claimed");

        let outcome = expire(&pool, &waiting.id, true).await.unwrap();
        assert!(outcome.changed, "expiry changed the row");
        assert_eq!(invocation_phase(&pool, &waiting.id).await, "uncertain");
        let (status, result) = effect_row(&pool, "effect_phone4").await;
        assert_eq!(status, "completed");
        assert_eq!(
            result,
            Some(json!({ "error": "The phone started but did not answer in time. Try again." }))
        );
    })
    .await;
}

/// Test 5: late answer, second answer, extra key, 21 apps: all
/// refused with nothing changed (W3, D4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_phone_bad_answers_refused() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "5").await;
        let client = reqwest::Client::new();
        let (status, _) = grant(&client, &fx, true).await;
        assert_eq!(status, 200);

        // Answer after the deadline.
        seed_run_effect(&pool, &fx, "run_phone5_1", "effect_phone5_1").await;
        let inv = start_invocation(&pool, &fx, "run_phone5_1", "effect_phone5_1", json!({}))
            .await
            .expect("invocation started")
            .id;
        let effect_id = "effect_phone5_1";
        let (_, reply) = claim_rpc(&client, &fx, &fx.device_token, &fx.cookie).await;
        assert_eq!(reply["json"]["work"].as_array().unwrap().len(), 1);
        sqlx::query(
            "UPDATE device_invocations SET deadline = now() - interval '1 second' WHERE id = $1",
        )
        .bind(&inv)
        .execute(&pool)
        .await
        .unwrap();
        let (_, reply) = result_rpc(
            &client,
            &fx,
            &fx.device_token,
            &fx.cookie,
            &inv,
            ok_result(),
        )
        .await;
        assert_eq!(reply["json"]["accepted"], false, "late answer");
        assert_eq!(invocation_phase(&pool, &inv).await, "claimed");
        assert_eq!(effect_row(&pool, effect_id).await.0, "executing");

        // Extra key, then 21 apps.
        seed_run_effect(&pool, &fx, "run_phone5_2", "effect_phone5_2").await;
        let inv = start_invocation(&pool, &fx, "run_phone5_2", "effect_phone5_2", json!({}))
            .await
            .expect("invocation started")
            .id;
        let effect_id = "effect_phone5_2";
        let (_, _) = claim_rpc(&client, &fx, &fx.device_token, &fx.cookie).await;
        let mut extra = ok_result();
        extra["surprise"] = json!(true);
        let (_, reply) = result_rpc(&client, &fx, &fx.device_token, &fx.cookie, &inv, extra).await;
        assert_eq!(reply["json"]["accepted"], false, "extra key");
        let mut many = ok_result();
        many["apps"] = json!(
            (0..21)
                .map(|i| json!({"name": format!("a{i}"), "packageName": "p", "foregroundMs": 1}))
                .collect::<Vec<_>>()
        );
        let (_, reply) = result_rpc(&client, &fx, &fx.device_token, &fx.cookie, &inv, many).await;
        assert_eq!(reply["json"]["accepted"], false, "21 apps");
        assert_eq!(invocation_phase(&pool, &inv).await, "claimed");
        assert_eq!(effect_row(&pool, effect_id).await.0, "executing");

        // Good answer, then a second answer changes nothing.
        let (_, reply) = result_rpc(
            &client,
            &fx,
            &fx.device_token,
            &fx.cookie,
            &inv,
            ok_result(),
        )
        .await;
        assert_eq!(reply["json"]["accepted"], true, "good answer");
        let (_, reply) = result_rpc(
            &client,
            &fx,
            &fx.device_token,
            &fx.cookie,
            &inv,
            ok_result(),
        )
        .await;
        assert_eq!(reply["json"]["accepted"], false, "second answer");
        assert_eq!(invocation_phase(&pool, &inv).await, "succeeded");
        assert_eq!(effect_row(&pool, effect_id).await.1, Some(ok_result()));
    })
    .await;
}

/// Test 6: expiry texts and phases, unclaimed and claimed (R4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_phone_expiry_texts() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "6").await;
        let client = reqwest::Client::new();
        let (status, _) = grant(&client, &fx, true).await;
        assert_eq!(status, 200);

        seed_run_effect(&pool, &fx, "run_phone6a", "effect_phone6a").await;
        let waiting = start_invocation(&pool, &fx, "run_phone6a", "effect_phone6a", json!({}))
            .await
            .expect("started");
        let outcome = expire(&pool, &waiting.id, true).await.unwrap();
        assert!(outcome.changed);
        assert_eq!(invocation_phase(&pool, &waiting.id).await, "expired");
        assert_eq!(
            effect_row(&pool, "effect_phone6a").await.1,
            Some(json!({ "error": "The phone did not pick up the request in time. Rakazo must be open on it; ask the user to open it and try again." }))
        );

        seed_run_effect(&pool, &fx, "run_phone6b", "effect_phone6b").await;
        let waiting = start_invocation(&pool, &fx, "run_phone6b", "effect_phone6b", json!({}))
            .await
            .expect("started");
        let (_, _) = claim_rpc(&client, &fx, &fx.device_token, &fx.cookie).await;
        let outcome = expire(&pool, &waiting.id, true).await.unwrap();
        assert!(outcome.changed);
        assert_eq!(invocation_phase(&pool, &waiting.id).await, "uncertain");
        assert_eq!(
            effect_row(&pool, "effect_phone6b").await.1,
            Some(json!({ "error": "The phone started but did not answer in time. Try again." }))
        );

        // Settled rows do not change again.
        let outcome = expire(&pool, &waiting.id, true).await.unwrap();
        assert!(!outcome.changed);
    })
    .await;
}

/// Test 8: granting twice writes one event; an iOS-platform
/// phone grants nothing (D3).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_phone_grant_events_and_platform() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "8").await;
        let client = reqwest::Client::new();
        let (status, _) = grant(&client, &fx, true).await;
        assert_eq!(status, 200);
        let (status, reply) = grant(&client, &fx, true).await;
        assert_eq!(status, 200);
        assert_eq!(reply["json"]["grants"], json!(["app_usage.today"]));
        assert_eq!(event_count(&pool, &fx.user_id, "device.granted").await, 1);
        let (status, _) = grant(&client, &fx, false).await;
        assert_eq!(status, 200);
        let (status, _) = grant(&client, &fx, false).await;
        assert_eq!(status, 200);
        assert_eq!(
            event_count(&pool, &fx.user_id, "device.grant_revoked").await,
            1
        );

        // An iOS-like platform value: granting changes nothing.
        sqlx::query("UPDATE user_devices SET platform = 'ios' WHERE id = $1")
            .bind(&fx.device_id)
            .execute(&pool)
            .await
            .unwrap();
        let (status, reply) = grant(&client, &fx, true).await;
        assert_eq!(status, 200);
        assert_eq!(reply["json"]["paired"], true);
        assert_eq!(reply["json"]["grants"], json!([]), "ios grants nothing");
        assert_eq!(event_count(&pool, &fx.user_id, "device.granted").await, 1);
    })
    .await;
}

/// Test 9: two starts for one effect id make one invocation,
/// sequentially and concurrently (R1, R5 at the db seam).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_phone_one_invocation_per_effect() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "9").await;
        let (status, _) = grant(&reqwest::Client::new(), &fx, true).await;
        assert_eq!(status, 200);
        seed_run_effect(&pool, &fx, "run_phone9", "effect_phone9").await;

        let first = start_invocation(&pool, &fx, "run_phone9", "effect_phone9", json!({}))
            .await
            .expect("first start");
        let second = start_invocation(&pool, &fx, "run_phone9", "effect_phone9", json!({}))
            .await
            .expect("second start");
        assert_eq!(first.id, second.id, "same invocation reused");

        seed_run_effect(&pool, &fx, "run_phone9b", "effect_phone9b").await;
        let pool2 = pool.clone();
        let fx_ref = &fx;
        let (a, b) = tokio::join!(
            start_invocation(&pool, fx_ref, "run_phone9b", "effect_phone9b", json!({})),
            start_invocation(&pool2, fx_ref, "run_phone9b", "effect_phone9b", json!({})),
        );
        let a = a.expect("race start a");
        let b = b.expect("race start b");
        assert_eq!(a.id, b.id, "concurrent starts share one invocation");

        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM device_invocations WHERE \"effectId\" = 'effect_phone9b'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
    })
    .await;
}
