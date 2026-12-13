//! TS-written row compatibility for sessions + verification (gated):
//! inserts `session` and `verification` rows in the exact forms Better
//! Auth 1.7.30 (via the TS server) writes them — raw session tokens,
//! plain `sign-in-otp-{email}` identifiers with `{hash}:{used}` values
//! and deterministic row ids, base64url-hashed `reset-password:`
//! identifiers, plain identity-confirmation rows with deterministic
//! reservation ids — then drives the Rust Postgres twin over them.
//! Also asserts the reverse: rows Rust writes use the TS forms, so TS
//! can read them back during shared-database operation.
//!
//! Format authority: packages/auth/src/index.ts:344-359 (storeIdentifier
//! overrides), :571-575 (emailOTP hashed/attempts), :408 (reset expiry),
//! packages/auth/src/account-security.ts:134 (raw session tokens),
//! identity-confirmation.ts (plain identity rows, hex code hash), and
//! better-auth@1.7.30 dist (db/verification.mjs,
//! db/verification-token-storage.mjs, plugins/email-otp/*).
//!
//! Gated like `pg_cutover.rs`: skips cleanly (pass) when
//! `TEST_DATABASE_URL` is unset/empty. Schema comes from the project's
//! own migrate path (`rakazo_db::migrate::migrate_all`).

use chrono::{DateTime, Utc};
use rakazo_api::auth_routes::AuthStore;
use rakazo_api::auth_store_pg::{
    PgAuthStore, deterministic_verification_id, reserve_verification_id,
};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use std::sync::Arc;

fn nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

/// Better Auth `generateId(n)` shape: alphanumeric, exactly n chars.
fn ts_token(seed: &str, clean: &str, len: usize) -> String {
    let mut token: String = format!("{seed}{clean}")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    while token.len() < len {
        token.push('x');
    }
    token.truncate(len);
    token
}

fn ms(ts_ms: i64) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp_millis(ts_ms).expect("fixture timestamp")
}

async fn insert_user(
    pool: &PgPool,
    id: &str,
    email: &str,
    name: &str,
    password: Option<&str>,
    now_ms: i64,
) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, TRUE, $4, $4)"#,
    )
    .bind(id)
    .bind(name)
    .bind(email)
    .bind(ms(now_ms))
    .execute(pool)
    .await
    .expect("insert user row");
    if let Some(password) = password {
        let hash = rakazo_auth::hash_password(password).expect("hash fixture password");
        sqlx::query(
            r#"INSERT INTO "account"
               ("id", "accountId", "providerId", "userId", "password", "createdAt", "updatedAt")
               VALUES ($1, $2, 'credential', $3, $4, $5, $5)"#,
        )
        .bind(format!("account_{id}"))
        .bind(id)
        .bind(id)
        .bind(hash)
        .bind(ms(now_ms))
        .execute(pool)
        .await
        .expect("insert credential account row");
    }
}

/// A session row exactly as BA `createSession` writes it: raw token,
/// TIMESTAMPTZ expiry, empty-string ip/userAgent when no headers rode along.
async fn insert_session(
    pool: &PgPool,
    id: &str,
    raw_token: &str,
    user_id: &str,
    created_ms: i64,
    expires_ms: i64,
    updated_ms: i64,
) {
    sqlx::query(
        r#"INSERT INTO "session"
           ("id", "expiresAt", "token", "createdAt", "updatedAt", "ipAddress", "userAgent", "userId")
           VALUES ($1, $2, $3, $4, $5, '', '', $6)"#,
    )
    .bind(id)
    .bind(ms(expires_ms))
    .bind(raw_token)
    .bind(ms(created_ms))
    .bind(ms(updated_ms))
    .bind(user_id)
    .execute(pool)
    .await
    .expect("insert session row");
}

async fn insert_verification(
    pool: &PgPool,
    id: &str,
    identifier: &str,
    value: &str,
    expires_ms: i64,
    created_ms: i64,
) {
    sqlx::query(
        r#"INSERT INTO "verification"
           ("id", "identifier", "value", "expiresAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $5)"#,
    )
    .bind(id)
    .bind(identifier)
    .bind(value)
    .bind(ms(expires_ms))
    .bind(ms(created_ms))
    .execute(pool)
    .await
    .expect("insert verification row");
}

async fn verification_row(pool: &PgPool, identifier: &str) -> Option<(String, String)> {
    sqlx::query(
        r#"SELECT "id" AS id, "value" AS value FROM "verification"
           WHERE "identifier" = $1 ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(identifier)
    .fetch_optional(pool)
    .await
    .expect("read verification row")
    .map(|r| (r.try_get("id").unwrap(), r.try_get("value").unwrap()))
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_ts_written_session_and_verification_rows_resolve_in_rust() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema via rakazo-db migrate path");

    let run = nonce();
    let clean: String = run.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let now = Utc::now().timestamp();
    let now_ms = now * 1000;
    let day_ms = 24 * 60 * 60 * 1000i64;
    let user_a = format!("user_tsA_{run}");
    let user_f = format!("user_tsF_{run}");
    let user_g = format!("user_tsG_{run}");
    let email_a = format!("tsa-{run}@example.com");
    let email_b = format!("tsb-{run}@example.com");
    let email_c = format!("tsc-{run}@example.com");
    let email_d = format!("tsd-{run}@example.com");
    let email_e = format!("tse-{run}@example.com");
    let email_f = format!("tsf-{run}@example.com");
    let email_g = format!("tsg-{run}@example.com");
    let store = PgAuthStore::new(pool.clone());

    insert_user(
        &pool,
        &user_a,
        &email_a,
        "Ts A",
        Some("old password 123"),
        now_ms,
    )
    .await;
    insert_user(
        &pool,
        &user_f,
        &email_f,
        "Ts F",
        Some("old password 123"),
        now_ms,
    )
    .await;
    // Passwordless user (SSO-shaped) for the identity-proof rows.
    insert_user(&pool, &user_g, &email_g, "Ts G", None, now_ms).await;

    // -- TS session row resolves, then signs out ----------------------
    let token_a1 = ts_token("Ts", &clean, 32);
    insert_session(
        &pool,
        &format!("session_tsA1_{run}"),
        &token_a1,
        &user_a,
        now_ms - 60_000,
        now_ms + 7 * day_ms,
        now_ms - 60_000,
    )
    .await;
    let (resolved_user, resolved_session) = store
        .resolve_session_token(&token_a1, now)
        .await
        .expect("resolve TS session")
        .expect("TS session live");
    assert_eq!(resolved_user.id, user_a);
    assert_eq!(resolved_session.user_id, user_a);
    store
        .sign_out(&token_a1)
        .await
        .expect("sign out TS session");
    assert!(
        store
            .resolve_session_token(&token_a1, now)
            .await
            .expect("resolve after sign-out")
            .is_none(),
        "signed-out TS session must not resolve"
    );

    // -- Sliding expiry: a 2-day-old TS session extends on read --------
    // Millisecond-bearing timestamps, like real TS rows (`new Date()`).
    let token_a2 = ts_token("Tu", &clean, 32);
    let created_a2 = now_ms - 2 * day_ms + 456;
    insert_session(
        &pool,
        &format!("session_tsA2_{run}"),
        &token_a2,
        &user_a,
        created_a2,
        created_a2 + 7 * day_ms,
        created_a2,
    )
    .await;
    let (_, slid) = store
        .resolve_session_token(&token_a2, now)
        .await
        .expect("resolve old TS session")
        .expect("old TS session live");
    assert!(
        (slid.expires_at_unix - (now + 7 * 24 * 3600)).abs() <= 2,
        "expiry slid to now+7d: {} vs now {now}",
        slid.expires_at_unix
    );
    // A fresh session does not slide.
    let token_a3 = ts_token("Tv", &clean, 32);
    insert_session(
        &pool,
        &format!("session_tsA3_{run}"),
        &token_a3,
        &user_a,
        now_ms,
        now_ms + 7 * day_ms,
        now_ms,
    )
    .await;
    let (_, fresh) = store
        .resolve_session_token(&token_a3, now)
        .await
        .expect("resolve fresh TS session")
        .expect("fresh TS session live");
    assert_eq!(fresh.expires_at_unix, now + 7 * 24 * 3600);

    // -- Rust-written session rows store the raw token (TS reads back) -
    let (raw_token, _) = store
        .create_session(&user_a, now)
        .await
        .expect("rust create session");
    let stored_token: String =
        sqlx::query(r#"SELECT "token" AS t FROM "session" WHERE "token" = $1"#)
            .bind(&raw_token)
            .fetch_one(&pool)
            .await
            .expect("rust session row keyed by raw token")
            .try_get("t")
            .unwrap();
    assert_eq!(stored_token, raw_token);
    assert_ne!(
        stored_token,
        rakazo_auth::hash_session_token(&raw_token),
        "session token must be raw at rest, TS form"
    );

    // -- Legacy Rust hash-form session rows still resolve --------------
    let legacy_token = ts_token("Tw", &clean, 32);
    insert_session(
        &pool,
        &format!("session_tsL_{run}"),
        &rakazo_auth::hash_session_token(&legacy_token),
        &user_a,
        now_ms,
        now_ms + 7 * day_ms,
        now_ms,
    )
    .await;
    assert!(
        store
            .resolve_session_token(&legacy_token, now)
            .await
            .expect("resolve legacy session")
            .is_some(),
        "pre-cutover hash-form session must still resolve"
    );
    assert!(
        store
            .delete_session(&legacy_token)
            .await
            .expect("delete legacy")
    );

    // -- TS sign-in OTP row verifies and is consumed -------------------
    let otp_b_id = rakazo_auth::sign_in_otp_identifier(&email_b);
    insert_verification(
        &pool,
        &deterministic_verification_id(&otp_b_id),
        &otp_b_id,
        &rakazo_auth::encode_stored_otp(&rakazo_auth::hash_otp("042069"), 0),
        now_ms + 600_000,
        now_ms,
    )
    .await;
    let (otp_user, otp_token, _) = store
        .verify_otp(&email_b, "042069", Some("Ts Otp"), now)
        .await
        .expect("verify TS OTP row");
    assert_eq!(otp_user.email, email_b);
    assert!(otp_user.email_verified);
    assert!(
        verification_row(&pool, &otp_b_id).await.is_none(),
        "TS OTP row consumed on verify"
    );
    // The session minted by OTP verify is stored raw (TS-readable).
    let minted: String = sqlx::query(r#"SELECT "token" AS t FROM "session" WHERE "token" = $1"#)
        .bind(&otp_token)
        .fetch_one(&pool)
        .await
        .expect("otp session row keyed by raw token")
        .try_get("t")
        .unwrap();
    assert_eq!(minted, otp_token);

    // -- TS OTP used-count carries across wrong guesses ----------------
    let otp_c_id = rakazo_auth::sign_in_otp_identifier(&email_c);
    insert_verification(
        &pool,
        &deterministic_verification_id(&otp_c_id),
        &otp_c_id,
        &rakazo_auth::encode_stored_otp(&rakazo_auth::hash_otp("123456"), 0),
        now_ms + 600_000,
        now_ms,
    )
    .await;
    for used in 1..=2u32 {
        let err = store
            .verify_otp(&email_c, "000000", None, now)
            .await
            .expect_err("wrong TS OTP refused");
        assert_eq!(err.code, "OTP_INVALID");
        let (_, value) = verification_row(&pool, &otp_c_id).await.expect("row kept");
        assert_eq!(
            value,
            rakazo_auth::encode_stored_otp(&rakazo_auth::hash_otp("123456"), used),
            "used-count persisted in TS form"
        );
    }
    // Third wrong guess exhausts the Rust budget (row deleted). TS
    // answers INVALID_OTP here and TOO_MANY_ATTEMPTS on the NEXT try;
    // the row end-state (dead code) is the same.
    let err = store
        .verify_otp(&email_c, "000000", None, now)
        .await
        .expect_err("exhausted OTP refused");
    assert_eq!(err.code, "OTP_TOO_MANY_ATTEMPTS");
    assert!(verification_row(&pool, &otp_c_id).await.is_none());

    // An exhausted TS row (used=3) refuses even the correct code.
    let otp_d_id = rakazo_auth::sign_in_otp_identifier(&email_d);
    insert_verification(
        &pool,
        &deterministic_verification_id(&otp_d_id),
        &otp_d_id,
        &rakazo_auth::encode_stored_otp(&rakazo_auth::hash_otp("123456"), 3),
        now_ms + 600_000,
        now_ms,
    )
    .await;
    let err = store
        .verify_otp(&email_d, "123456", None, now)
        .await
        .expect_err("exhausted TS OTP refused");
    assert_eq!(err.code, "OTP_TOO_MANY_ATTEMPTS");
    assert!(verification_row(&pool, &otp_d_id).await.is_none());

    // -- Rust-issued OTP rows are TS-shaped (id included) --------------
    let code_e = store
        .issue_otp(&email_e, now)
        .await
        .expect("rust issue OTP");
    let otp_e_id = rakazo_auth::sign_in_otp_identifier(&email_e);
    let (row_e_id, value_e) = verification_row(&pool, &otp_e_id)
        .await
        .expect("rust OTP row in TS identifier");
    assert_eq!(row_e_id, deterministic_verification_id(&otp_e_id));
    assert_eq!(
        value_e,
        rakazo_auth::encode_stored_otp(&rakazo_auth::hash_otp(&code_e), 0)
    );
    store
        .verify_otp(&email_e, &code_e, Some("Ts E"), now)
        .await
        .expect("verify rust OTP row");

    // -- TS password-reset row completes; sessions revoked -------------
    let token_f = ts_token("Tr", &clean, 24);
    let session_f_token = ts_token("Tf", &clean, 32);
    insert_session(
        &pool,
        &format!("session_tsF_{run}"),
        &session_f_token,
        &user_f,
        now_ms,
        now_ms + 7 * day_ms,
        now_ms,
    )
    .await;
    let reset_f_id = rakazo_auth::reset_password_identifier(&token_f);
    insert_verification(
        &pool,
        &format!("tsreset_{run}"),
        &reset_f_id,
        &user_f,
        now_ms + 3_600_000,
        now_ms,
    )
    .await;
    store
        .reset_password(&token_f, "new password 456", now)
        .await
        .expect("complete reset from TS row");
    assert!(verification_row(&pool, &reset_f_id).await.is_none());
    assert!(
        store
            .resolve_session_token(&session_f_token, now)
            .await
            .expect("resolve revoked session")
            .is_none(),
        "reset revokes every session (revokeSessionsOnPasswordReset)"
    );
    let (signed_in, _, _) = store
        .sign_in(&email_f, "new password 456", now)
        .await
        .expect("sign in with reset password");
    assert_eq!(signed_in.id, user_f);
    let replay = store
        .reset_password(&token_f, "new password 456", now)
        .await
        .expect_err("reset replay refused");
    assert_eq!(replay.code, "INVALID_TOKEN");

    // -- Rust-issued reset rows are TS-shaped --------------------------
    let issued = store
        .request_password_reset(&email_f, now)
        .await
        .expect("rust request reset")
        .expect("reset token issued");
    let issued_id = rakazo_auth::reset_password_identifier(&issued);
    let (_, issued_value) = verification_row(&pool, &issued_id)
        .await
        .expect("rust reset row in TS identifier");
    assert_eq!(issued_value, user_f);

    // -- TS identity-confirmation rows (custom plugin forms) -----------
    let pg = Arc::new(PgAuthStore::new(pool.clone()));
    let auth = AuthStore::new_in_memory().with_pg_backend(pg.clone());
    let session_g = format!("session_tsG_{run}");
    insert_session(
        &pool,
        &session_g,
        &ts_token("Tg", &clean, 32),
        &user_g,
        now_ms,
        now_ms + 7 * day_ms,
        now_ms,
    )
    .await;
    // identity-code-{sessionId} = {userId}:{hex(sha256(code))}:0, plain.
    let code_key = rakazo_auth::identity_code_key(&session_g);
    insert_verification(
        &pool,
        &format!("tsidcode_{run}"),
        &code_key,
        &rakazo_auth::identity_code_value(&user_g, &rakazo_auth::hash_identity_code("654321"), 0),
        now_ms + 600_000,
        now_ms,
    )
    .await;
    let found = auth
        .find_verification(&code_key)
        .await
        .expect("find identity code")
        .expect("TS identity-code row readable");
    assert_eq!(
        found.value,
        rakazo_auth::identity_code_value(&user_g, &rakazo_auth::hash_identity_code("654321"), 0)
    );
    let consumed = auth
        .consume_verification(&code_key)
        .await
        .expect("consume identity code")
        .expect("identity code consumable once");
    assert_eq!(consumed.value, found.value);
    assert!(
        auth.consume_verification(&code_key)
            .await
            .expect("consume again")
            .is_none(),
        "identity code is single-use"
    );

    // identity-confirmed-{sessionId} = userId proof row.
    let confirmation_key = rakazo_auth::identity_confirmation_key(&session_g);
    insert_verification(
        &pool,
        &format!("tsidconf_{run}"),
        &confirmation_key,
        &user_g,
        now_ms + 300_000,
        now_ms,
    )
    .await;
    assert!(
        auth.has_recent_identity_confirmation(&session_g, &user_g, now_ms)
            .await
            .expect("has recent confirmation")
    );
    assert!(
        !auth
            .has_recent_identity_confirmation(&session_g, &user_a, now_ms)
            .await
            .expect("has recent confirmation foreign")
    );

    // identity-attempt-{userId}-{slot} reserve rows share BA's
    // deterministic reservation id with TS: a TS-held slot refuses a
    // Rust reserve, and a Rust reserve lands under the TS id.
    let attempt0 = rakazo_auth::identity_attempt_key(&user_g, 0);
    insert_verification(
        &pool,
        &reserve_verification_id(&attempt0),
        &attempt0,
        &user_g,
        now_ms + 900_000,
        now_ms,
    )
    .await;
    assert!(
        !pg.reserve_verification(&attempt0, &user_g, now_ms + 900_000, now_ms)
            .await
            .expect("reserve over TS-held slot"),
        "TS-held attempt slot refuses Rust reserve (shared PK gate)"
    );
    let attempt1 = rakazo_auth::identity_attempt_key(&user_g, 1);
    assert!(
        pg.reserve_verification(&attempt1, &user_g, now_ms + 900_000, now_ms)
            .await
            .expect("reserve free slot")
    );
    let (_, held_value) = verification_row(&pool, &attempt1)
        .await
        .expect("rust reserve row");
    assert_eq!(held_value, user_g);
    let held_id: String =
        sqlx::query(r#"SELECT "id" AS id FROM "verification" WHERE "identifier" = $1"#)
            .bind(&attempt1)
            .fetch_one(&pool)
            .await
            .expect("reserve row by identifier")
            .try_get("id")
            .unwrap();
    assert_eq!(held_id, reserve_verification_id(&attempt1));
    assert!(
        !pg.reserve_verification(&attempt1, &user_g, now_ms + 900_000, now_ms)
            .await
            .expect("reserve held slot"),
        "second reserve on a held slot refuses"
    );

    // -- Cleanup this run's rows (shared QA database stays reusable) ---
    for identifier in [
        otp_b_id,
        otp_c_id,
        otp_d_id,
        otp_e_id,
        issued_id,
        code_key,
        confirmation_key,
        attempt0,
        attempt1,
    ] {
        let _ = sqlx::query(r#"DELETE FROM "verification" WHERE "identifier" = $1"#)
            .bind(&identifier)
            .execute(&pool)
            .await;
    }
    for user_id in [&user_a, &user_f, &user_g] {
        let _ = sqlx::query(r#"DELETE FROM "session" WHERE "userId" = $1"#)
            .bind(user_id)
            .execute(&pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM "account" WHERE "userId" = $1"#)
            .bind(user_id)
            .execute(&pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM "user" WHERE "id" = $1"#)
            .bind(user_id)
            .execute(&pool)
            .await;
    }
    // Users created by OTP verify (emails b and e).
    for email in [&email_b, &email_e] {
        let _ = sqlx::query(
            r#"DELETE FROM "session" WHERE "userId" IN
               (SELECT "id" FROM "user" WHERE "email" = $1)"#,
        )
        .bind(email)
        .execute(&pool)
        .await;
        let _ = sqlx::query(r#"DELETE FROM "user" WHERE "email" = $1"#)
            .bind(email)
            .execute(&pool)
            .await;
    }
    pool.close().await;
}
