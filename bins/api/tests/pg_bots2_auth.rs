//! Postgres bots2 + auth persistence proof (gated): boots the served
//! `live_router` with `RAKAZO_STORE=postgres` over a real pool and
//! drives, over HTTP, the bots2 class (`archive`/`restore`/`duplicate`/
//! email claim/webhook secrets/import/template shares) plus OTP
//! issuance/verify and password-reset persistence, then asserts the
//! rows landed in the exported-schema tables (`bots`,
//! `bot_email_addresses`, `secrets`, `agent_imports`,
//! `bot_template_shares`, `verification`, `passkey`, `account`) so a
//! silent in-memory fallback cannot pass.
//!
//! Gated like `pg_cutover.rs`: skips cleanly (pass) when
//! `TEST_DATABASE_URL` is unset/empty. Run with e.g.
//! `TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55442/rakazo_qa`.
//! Schema comes from the project's own migrate path
//! (`rakazo_db::migrate::migrate_all`), never hand-rolled DDL.
//! `bots.setComputer` switches link a `computers` row on PG (the
//! same-mode `team` no-op and a real `dedicated` switch are asserted
//! below; the deep switch proof lives in `pg_set_computer.rs`).

use rakazo_api::app::{AppState, live_router, selected_pg_stores};
use rakazo_api::auth_store_pg::PgAuthStore;
use rakazo_api::rpc_bots2::{Bots2Store, PgBots2Store};
use rakazo_api::store_pg::PgStore;
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use std::sync::Arc;

fn nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

async fn rpc(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    path: &str,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    let resp = client
        .post(format!("{base}{path}"))
        .header("cookie", cookie)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let value = resp
        .json::<serde_json::Value>()
        .await
        .unwrap_or(serde_json::Value::Null);
    (status, value)
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bots2_and_auth_persistence_over_postgres() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // This integration-test binary is its own process with this one
    // test, so the env selection cannot leak into sibling binaries.
    // SAFETY: single-threaded access within this test binary.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
        std::env::set_var("INBOUND_EMAIL_DOMAIN", "mail.example.com");
    }
    let run = nonce();
    let admin_email = format!("pgbots2-admin-{run}@example.com");
    // SAFETY: same single-test-binary access as above.
    unsafe { std::env::set_var("RAKAZO_ADMIN_EMAILS", &admin_email) };

    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema via rakazo-db migrate path");

    let state = AppState::new(Some(url.clone()));
    assert!(
        selected_pg_stores(&state).is_some(),
        "RAKAZO_STORE=postgres + pool must resolve the PG store twins"
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, live_router(state)).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();
    let email = format!("pgbots2-{run}@example.com");

    // Sign up the owner and the admin over HTTP (PG-backed AuthStore).
    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&serde_json::json!({
            "email": email, "password": "correct horse battery", "name": "Pg Bots2"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200, "sign-up must succeed over PG");
    let signup_body = signup.json::<serde_json::Value>().await.unwrap();
    let token = signup_body["token"].as_str().unwrap().to_owned();
    let user_id = signup_body["user"]["id"].as_str().unwrap().to_owned();
    let cookie = format!("better-auth.session_token={token}");
    let space_id = format!("space_{user_id}");

    let admin_signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&serde_json::json!({
            "email": admin_email, "password": "correct horse battery", "name": "Pg Admin"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(admin_signup.status(), 200, "admin sign-up over PG");
    let admin_body = admin_signup.json::<serde_json::Value>().await.unwrap();
    let admin_token = admin_body["token"].as_str().unwrap().to_owned();
    let admin_user_id = admin_body["user"]["id"].as_str().unwrap().to_owned();
    let admin_cookie = format!("better-auth.session_token={admin_token}");

    // Create a bot over `bots.create` (PG), then drive bots2 over the
    // same rows: archive -> listArchived -> restore.
    let (status, created) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/create",
        serde_json::json!({"json": {"name": "Alpha", "instructions": "do things"}}),
    )
    .await;
    assert_eq!(status, 200, "bots.create: {created}");
    let bot_id = created["json"]["id"].as_str().unwrap().to_owned();

    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/archive",
        serde_json::json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(status, 200, "archive: {body}");
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/listArchived",
        serde_json::json!({"json": null}),
    )
    .await;
    assert_eq!(status, 200, "listArchived: {body}");
    assert_eq!(
        body["json"].as_array().unwrap().len(),
        1,
        "archived listed: {body}"
    );
    assert!(
        body["json"][0]["archivedAt"].is_string(),
        "archivedAt stamped: {body}"
    );
    let archived_at: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query(r#"SELECT "archivedAt" AS a FROM "bots" WHERE "id" = $1"#)
            .bind(&bot_id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("a")
            .unwrap();
    assert!(archived_at.is_some(), "bots.archivedAt persisted in PG");

    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/restore",
        serde_json::json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(status, 200, "restore: {body}");
    let (_status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/listArchived",
        serde_json::json!({"json": null}),
    )
    .await;
    assert_eq!(
        body["json"].as_array().unwrap().len(),
        0,
        "restored: {body}"
    );

    // Duplicate lands a new PG bot row.
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/duplicate",
        serde_json::json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(status, 200, "duplicate: {body}");
    assert_eq!(body["json"]["name"], "Alpha copy");
    let dup_id = body["json"]["id"].as_str().unwrap().to_owned();
    assert_ne!(dup_id, bot_id);

    // setComputer: same-mode (team) no-op answers; a real switch to
    // dedicated links a computers row on PG (deep proof in
    // pg_set_computer.rs).
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/setComputer",
        serde_json::json!({"json": {"botId": bot_id, "mode": "team"}}),
    )
    .await;
    assert_eq!(status, 200, "setComputer team no-op: {body}");
    assert_eq!(body["json"]["computerMode"], "team", "{body}");
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/setComputer",
        serde_json::json!({"json": {"botId": bot_id, "mode": "dedicated"}}),
    )
    .await;
    assert_eq!(status, 200, "setComputer switch to dedicated: {body}");
    assert_eq!(body["json"]["computerMode"], "dedicated", "{body}");
    let scope: String = sqlx::query(
        r#"SELECT c."scope" AS s FROM "bots" b
           JOIN "computers" c ON c."id" = b."computerId" WHERE b."id" = $1"#,
    )
    .bind(&bot_id)
    .fetch_one(&pool)
    .await
    .unwrap()
    .try_get("s")
    .unwrap();
    assert_eq!(scope, "dedicated", "dedicated computer linked in PG");

    // Email claim persists in bot_email_addresses.
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/claimEmailAddress",
        serde_json::json!({"json": {"botId": bot_id, "name": "alpha-mail"}}),
    )
    .await;
    assert_eq!(status, 200, "claimEmailAddress: {body}");
    assert_eq!(body["json"]["address"], "alpha-mail@mail.example.com");
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/emailAddress",
        serde_json::json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(status, 200, "emailAddress: {body}");
    assert_eq!(body["json"]["address"], "alpha-mail@mail.example.com");
    let claimed_for: String =
        sqlx::query(r#"SELECT "botId" AS b FROM "bot_email_addresses" WHERE "name" = $1"#)
            .bind("alpha-mail")
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("b")
            .unwrap();
    assert_eq!(claimed_for, bot_id, "bot_email_addresses row in PG");

    // Webhook secret lifecycle persists in secrets + bots.webhookSecretId.
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/ensureWebhookSecret",
        serde_json::json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(status, 200, "ensureWebhookSecret: {body}");
    let secret = body["json"]["secret"].as_str().unwrap().to_owned();
    assert_eq!(body["json"]["webhookConfigured"], true);
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/ensureWebhookSecret",
        serde_json::json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(status, 200, "second ensure: {body}");
    assert!(
        body["json"].get("secret").is_none(),
        "kept key returns no secret: {body}"
    );
    // Reveal requires fresh identity confirmation (review H10).
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/revealWebhookSecret",
        serde_json::json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(status, 403, "unconfirmed reveal refused: {body}");
    assert_eq!(
        body["json"]["code"], "IDENTITY_CONFIRMATION_REQUIRED",
        "{body}"
    );
    let confirmed = client
        .post(format!("{base}/api/auth/confirm-identity"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"password": "correct horse battery"}))
        .send()
        .await
        .unwrap();
    assert_eq!(confirmed.status(), 200, "confirm-identity accepts");
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/revealWebhookSecret",
        serde_json::json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(status, 200, "confirmed reveal: {body}");
    assert_eq!(body["json"]["secret"], secret);
    let (status, rotated) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/rotateWebhookSecret",
        serde_json::json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(status, 200, "rotate: {rotated}");
    let secret2 = rotated["json"]["secret"].as_str().unwrap().to_owned();
    assert_ne!(secret2, secret);
    let stored_secret: String = sqlx::query(
        r#"SELECT s."ciphertext" AS c FROM "secrets" s
           JOIN "bots" b ON b."webhookSecretId" = s."id" WHERE b."id" = $1"#,
    )
    .bind(&bot_id)
    .fetch_one(&pool)
    .await
    .unwrap()
    .try_get("c")
    .unwrap();
    assert_eq!(
        stored_secret, secret2,
        "rotated secret persisted in PG secrets"
    );

    // Import create is idempotent via agent_imports on PG.
    let import_key = format!("pg-import-{run}");
    let import_body = serde_json::json!({"json": {
        "importKey": import_key,
        "files": [{"path": "brief.md", "content": "# Weekly Brief\n\nDo the weekly thing."}],
        "name": "Imported One",
        "description": "",
        "selection": {"instructions": ["brief.md"], "memory": [], "skills": []},
    }});
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/importCreate",
        import_body.clone(),
    )
    .await;
    assert_eq!(status, 200, "importCreate: {body}");
    let imported_id = body["json"]["id"].as_str().unwrap().to_owned();
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/importCreate",
        import_body,
    )
    .await;
    assert_eq!(status, 200, "importCreate replay: {body}");
    assert_eq!(
        body["json"]["id"], imported_id,
        "replay returns the same PG bot"
    );
    let import_bot_row: String =
        sqlx::query(r#"SELECT "botId" AS b FROM "agent_imports" WHERE "importKey" = $1"#)
            .bind(&import_key)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("b")
            .unwrap();
    assert_eq!(import_bot_row, imported_id, "agent_imports row in PG");

    // Template share lifecycle on PG: owner shares (fingerprint from
    // the PG draft), admin lists + approves, listing creates a bot.
    let shareable_body = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/create",
        serde_json::json!({"json": {"name": "Shareable", "instructions": "do things"}}),
    )
    .await;
    assert_eq!(
        shareable_body.0, 200,
        "shareable create: {}",
        shareable_body.1
    );
    let shareable_id = shareable_body.1["json"]["id"].as_str().unwrap().to_owned();
    let pg_bots2 = Bots2Store::Postgres(Arc::new(PgBots2Store::new(Arc::new(PgStore::new(
        pool.clone(),
    )))));
    let owner_actor = rakazo_contracts::ids::Actor {
        user_id: rakazo_contracts::ids::Id::new(user_id.clone()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space_id.clone()).unwrap(),
        email: email.clone(),
        is_deployment_owner: false,
    };
    let draft = pg_bots2
        .template_draft(&owner_actor, &shareable_id, false)
        .await
        .expect("PG template draft");
    let fingerprint = pg_bots2.template_fingerprint(&draft);
    let (status, body) = rpc(&client, &base, &cookie, "/rpc/bots/shareTemplate",
        serde_json::json!({"json": {"botId": shareable_id, "fingerprint": fingerprint, "summary": "A shareable bot"}})).await;
    assert_eq!(status, 200, "shareTemplate: {body}");
    assert_eq!(body["json"]["status"], "pending");
    let share_row: String =
        sqlx::query(r#"SELECT "status" AS s FROM "bot_template_shares" WHERE "botId" = $1"#)
            .bind(&shareable_id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("s")
            .unwrap();
    assert_eq!(share_row, "pending", "bot_template_shares row in PG");
    let share_id = body["json"]["id"].as_str().unwrap().to_owned();

    let (status, body) = rpc(
        &client,
        &base,
        &admin_cookie,
        "/rpc/bots/templateShares",
        serde_json::json!({"json": {"status": "pending"}}),
    )
    .await;
    assert_eq!(status, 200, "templateShares (admin): {body}");
    assert_eq!(body["json"].as_array().unwrap().len(), 1);
    let (status, body) = rpc(
        &client,
        &base,
        &admin_cookie,
        "/rpc/bots/reviewTemplateShare",
        serde_json::json!({"json": {"id": share_id, "decision": "approve"}}),
    )
    .await;
    assert_eq!(status, 200, "reviewTemplateShare approve: {body}");
    assert_eq!(body["json"]["status"], "approved");
    let approved_row: String =
        sqlx::query(r#"SELECT "status" AS s FROM "bot_template_shares" WHERE "id" = $1"#)
            .bind(&share_id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("s")
            .unwrap();
    assert_eq!(approved_row, "approved", "approval persisted in PG");

    // OTP persistence: issue through the PG twin (the HTTP send path
    // only exposes the code by email), wrong guesses decrement the
    // persisted attempts, correct code signs in and consumes the row.
    let pg_auth = PgAuthStore::new(pool.clone());
    let now = chrono::Utc::now().timestamp();
    let otp_email = format!("pgotp-{run}@example.com");
    let code = pg_auth
        .issue_otp(&otp_email, now)
        .await
        .expect("issue OTP on PG");
    let identifier = rakazo_auth::sign_in_otp_identifier(&otp_email);
    let otp_row: Option<(String, chrono::DateTime<chrono::Utc>)> = sqlx::query(
        r#"SELECT "value" AS v, "expiresAt" AS e FROM "verification" WHERE "identifier" = $1"#,
    )
    .bind(&identifier)
    .fetch_optional(&pool)
    .await
    .unwrap()
    .map(|r| (r.try_get("v").unwrap(), r.try_get("e").unwrap()));
    let (otp_value, _) = otp_row.expect("verification OTP row in PG");
    assert_eq!(
        otp_value,
        rakazo_auth::encode_stored_otp(&rakazo_auth::hash_otp(&code), 0),
        "TS-form OTP value persisted: {otp_value}"
    );
    assert!(
        !otp_value.contains(&code),
        "raw code never stored: {otp_value}"
    );

    // HTTP send-verification-otp also lands a verification row.
    let http_otp_email = format!("pgotp-http-{run}@example.com");
    let send = client
        .post(format!("{base}/api/auth/email-otp/send-verification-otp"))
        .json(&serde_json::json!({"email": http_otp_email, "type": "sign-in"}))
        .send()
        .await
        .unwrap();
    assert_eq!(send.status(), 200, "send-verification-otp over PG");
    let http_identifier = rakazo_auth::sign_in_otp_identifier(&http_otp_email);
    let http_row_count: i64 =
        sqlx::query(r#"SELECT COUNT(*) AS c FROM "verification" WHERE "identifier" = $1"#)
            .bind(&http_identifier)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("c")
            .unwrap();
    assert_eq!(http_row_count, 1, "HTTP-issued OTP row in PG");

    let wrong = if code == "000000" { "111111" } else { "000000" };
    for attempt in 0..2 {
        let resp = client
            .post(format!("{base}/api/auth/sign-in/email-otp"))
            .json(&serde_json::json!({"email": otp_email, "otp": wrong}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "wrong OTP attempt {attempt}");
    }
    let after_wrong: String =
        sqlx::query(r#"SELECT "value" AS v FROM "verification" WHERE "identifier" = $1"#)
            .bind(&identifier)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("v")
            .unwrap();
    assert_eq!(
        after_wrong,
        rakazo_auth::encode_stored_otp(&rakazo_auth::hash_otp(&code), 2),
        "two wrong guesses persisted as used=2: {after_wrong}"
    );

    let verify = client
        .post(format!("{base}/api/auth/sign-in/email-otp"))
        .json(&serde_json::json!({"email": otp_email, "otp": code, "name": "Otp User"}))
        .send()
        .await
        .unwrap();
    assert_eq!(verify.status(), 200, "OTP verify signs in over PG");
    let verify_body = verify.json::<serde_json::Value>().await.unwrap();
    assert_eq!(verify_body["user"]["emailVerified"], true);
    let otp_user_id = verify_body["user"]["id"].as_str().unwrap().to_owned();
    let consumed: i64 =
        sqlx::query(r#"SELECT COUNT(*) AS c FROM "verification" WHERE "identifier" = $1"#)
            .bind(&identifier)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("c")
            .unwrap();
    assert_eq!(consumed, 0, "OTP row consumed on verify");

    // Password-reset persistence: token row in verification, HTTP
    // reset consumes it, revokes sessions, new password signs in.
    let reset_token = pg_auth
        .request_password_reset(&email, now)
        .await
        .expect("request reset on PG")
        .expect("reset token issued");
    let reset_identifier = rakazo_auth::reset_password_identifier(&reset_token);
    let reset_owner: String =
        sqlx::query(r#"SELECT "value" AS v FROM "verification" WHERE "identifier" = $1"#)
            .bind(&reset_identifier)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("v")
            .unwrap();
    assert_eq!(reset_owner, user_id, "reset row names the user in PG");

    let reset = client
        .post(format!("{base}/api/auth/reset-password"))
        .json(&serde_json::json!({"newPassword": "another password 9", "token": reset_token}))
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), 200, "reset-password over PG");
    let reset_gone: i64 =
        sqlx::query(r#"SELECT COUNT(*) AS c FROM "verification" WHERE "identifier" = $1"#)
            .bind(&reset_identifier)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("c")
            .unwrap();
    assert_eq!(reset_gone, 0, "reset token consumed");
    let replay = client
        .post(format!("{base}/api/auth/reset-password"))
        .json(&serde_json::json!({"newPassword": "another password 9", "token": reset_token}))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), 400, "reset replay refused");
    let old_session = client
        .get(format!("{base}/api/auth/get-session"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        old_session.json::<serde_json::Value>().await.unwrap(),
        serde_json::Value::Null,
        "reset revoked the signup session"
    );
    let new_signin = client
        .post(format!("{base}/api/auth/sign-in/email"))
        .json(&serde_json::json!({"email": email, "password": "another password 9"}))
        .send()
        .await
        .unwrap();
    assert_eq!(new_signin.status(), 200, "new password signs in over PG");

    // Passkey credentials persist in the passkey table and list over
    // HTTP for the owning session (handler PG delegation).
    let record = rakazo_auth::CredentialRecord {
        id: format!("passkey_pg_{run}"),
        name: Some("PG key".into()),
        user_id: user_id.clone(),
        credential_id: format!("cred-pg-{run}"),
        public_key: b"fake-public-key-bytes".to_vec(),
        counter: 7,
        device_type: "multiDevice".into(),
        backed_up: true,
        transports: "internal".into(),
        aaguid: None,
        created_at_unix: now,
        updated_at_unix: now,
        native: None,
    };
    assert!(
        pg_auth
            .insert_passkey(&record)
            .await
            .expect("insert passkey"),
        "first insert lands"
    );
    assert!(
        !pg_auth
            .insert_passkey(&record)
            .await
            .expect("duplicate insert"),
        "duplicate credential refused"
    );
    let listed = pg_auth
        .list_passkeys_for_user(&user_id)
        .await
        .expect("list passkeys");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].counter, 7);
    assert_eq!(listed[0].public_key, b"fake-public-key-bytes".to_vec());

    let new_cookie_token = new_signin.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let passkeys = client
        .get(format!("{base}/api/auth/passkey/list-user-passkeys"))
        .header(
            "cookie",
            format!("better-auth.session_token={new_cookie_token}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(passkeys.status(), 200, "list-user-passkeys over PG");
    let passkeys_body = passkeys.json::<serde_json::Value>().await.unwrap();
    assert_eq!(
        passkeys_body.as_array().unwrap().len(),
        1,
        "PG credential lists over HTTP: {passkeys_body}"
    );
    assert_eq!(passkeys_body[0]["credentialID"], record.credential_id);

    // Cleanup this run's rows (shared QA database stays reusable).
    cleanup(
        &pool,
        &space_id,
        &[&user_id, &admin_user_id, &otp_user_id],
        &[&bot_id, &dup_id, &imported_id, &shareable_id],
        &email,
        &admin_email,
        &otp_email,
        &http_otp_email,
    )
    .await;
    pool.close().await;
}

#[allow(clippy::too_many_arguments)]
async fn cleanup(
    pool: &PgPool,
    space_id: &str,
    user_ids: &[&str],
    bot_ids: &[&str],
    email: &str,
    admin_email: &str,
    otp_email: &str,
    http_otp_email: &str,
) {
    for bot_id in bot_ids {
        let _ = sqlx::query(r#"DELETE FROM "bot_email_addresses" WHERE "botId" = $1"#)
            .bind(bot_id)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM "bot_template_shares" WHERE "botId" = $1"#)
            .bind(bot_id)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM "agent_imports" WHERE "botId" = $1"#)
            .bind(bot_id)
            .execute(pool)
            .await;
        let _ = sqlx::query(
            r#"DELETE FROM "secrets" WHERE "id" IN
               (SELECT "webhookSecretId" FROM "bots" WHERE "id" = $1)"#,
        )
        .bind(bot_id)
        .execute(pool)
        .await;
    }
    for user_id in user_ids {
        let _ = sqlx::query(r#"DELETE FROM "passkey" WHERE "userId" = $1"#)
            .bind(user_id)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM "agent_imports" WHERE "userId" = $1"#)
            .bind(user_id)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM "session" WHERE "userId" = $1"#)
            .bind(user_id)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM "account" WHERE "userId" = $1"#)
            .bind(user_id)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM "user" WHERE "id" = $1"#)
            .bind(user_id)
            .execute(pool)
            .await;
    }
    for identifier_email in [otp_email, http_otp_email] {
        let identifier = rakazo_auth::sign_in_otp_identifier(identifier_email);
        let _ = sqlx::query(r#"DELETE FROM "verification" WHERE "identifier" = $1"#)
            .bind(&identifier)
            .execute(pool)
            .await;
    }
    let _ = sqlx::query(r#"DELETE FROM "verification" WHERE "value" IN ($1, $2)"#)
        .bind(email)
        .bind(admin_email)
        .execute(pool)
        .await;
    let _ = sqlx::query(
        r#"DELETE FROM "messages" WHERE "threadId" IN
           (SELECT "id" FROM "threads" WHERE "spaceId" = $1)"#,
    )
    .bind(space_id)
    .execute(pool)
    .await;
    let _ = sqlx::query(r#"DELETE FROM "thread_reads" WHERE "spaceId" = $1"#)
        .bind(space_id)
        .execute(pool)
        .await;
    let _ = sqlx::query(
        r#"DELETE FROM "chat_group_members" WHERE "groupId" IN
           (SELECT "id" FROM "chat_groups" WHERE "spaceId" = $1)"#,
    )
    .bind(space_id)
    .execute(pool)
    .await;
    let _ = sqlx::query(r#"DELETE FROM "chat_groups" WHERE "spaceId" = $1"#)
        .bind(space_id)
        .execute(pool)
        .await;
    let _ = sqlx::query(r#"DELETE FROM "threads" WHERE "spaceId" = $1"#)
        .bind(space_id)
        .execute(pool)
        .await;
    let _ = sqlx::query(r#"DELETE FROM "bots" WHERE "spaceId" = $1"#)
        .bind(space_id)
        .execute(pool)
        .await;
    // Admin space rows (templateShares actor space is unused for the
    // share rows, but sign-up sessions/accounts above cover the user).
    let _ = sqlx::query(r#"DELETE FROM "bots" WHERE "userId" IN ($1, $2, $3)"#)
        .bind(user_ids[0])
        .bind(user_ids[1])
        .bind(user_ids[2])
        .execute(pool)
        .await;
}
