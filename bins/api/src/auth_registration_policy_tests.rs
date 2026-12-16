use super::*;
use crate::auth_routes::{OauthAccountRecord, UserRecord};
use rakazo_auth::CredentialRecord;

const RESET_REQUEST: &str = "/api/auth/request-password-reset";
const RESET: &str = "/api/auth/reset-password";
const INVALID_EMAIL: &str = "user@department@example.test";
const MISSING_EMAIL: &str = "missing@example.test";
const NEW_PASSWORD: &str = "new password 2";

pub(super) async fn password_disabled(mut store: AuthStore) {
    let enabled = store.clone();
    let now = now_unix();
    let (user, _, _) = enabled.sign_up(EMAIL, PASSWORD, None, now).await.unwrap();
    let config = rakazo_auth::PasskeyConfig::from_web_origin(APP_ORIGIN, &[]).unwrap();
    store.set_passkey_service(rakazo_auth::PasskeyService::new(
        Some(config),
        Arc::new(rakazo_auth::HandRolledOptionsVerifier),
    ));
    add_credentials(&enabled, &user, now).await;
    let record = enabled
        .passkey_list_for_user(&user.id)
        .await
        .unwrap()
        .remove(0);
    let enabled_router = app(enabled.clone());
    let available = get_cookie(&enabled_router, "/api/auth/capabilities", None).await;
    let available = body_json(available).await;
    assert_eq!(available["passkeyRpId"], "rakazo.example.test");
    assert_eq!(
        available["passkeySignInUrl"],
        format!("{APP_ORIGIN}/api/auth/mobile-passkey")
    );
    let options = get_cookie(
        &enabled_router,
        "/api/auth/passkey/generate-authenticate-options",
        None,
    )
    .await;
    assert_eq!(options.status(), StatusCode::OK);
    let otp = enabled.issue_otp(EMAIL, now).await.unwrap();
    let reset = enabled
        .request_password_reset(EMAIL, now)
        .await
        .unwrap()
        .unwrap();
    store.signup_policy = SignupPolicy::read(|key| match key {
        "AUTH_PASSWORD_ENABLED" => Ok("false".into()),
        _ => Err(VarError::NotPresent),
    })
    .unwrap();
    if let Some(pg) = &mut store.pg {
        Arc::make_mut(pg).set_signup_policy(store.signup_policy.clone());
    }

    let router = app(store.clone());
    for (path, body) in [
        (PASSWORD_SIGNUP, signup_body(MISSING_EMAIL)),
        (PASSWORD_SIGNIN, signup_body(EMAIL)),
        (OTP_ISSUE, otp_request(EMAIL)),
        (OTP_SIGNIN, json!({ "email": EMAIL, "otp": otp })),
        (RESET_REQUEST, json!({ "email": EMAIL })),
        (
            RESET,
            json!({ "token": reset, "newPassword": NEW_PASSWORD }),
        ),
    ] {
        let response = post_json(&router, path, body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        assert_eq!(
            body_json(response).await["code"],
            "PASSWORD_AUTH_DISABLED",
            "{path}"
        );
        let invalid_body = post_json(&router, path, json!({})).await;
        assert_eq!(invalid_body.status(), StatusCode::FORBIDDEN, "{path}");
    }
    for path in [
        "/api/auth/passkey/generate-register-options",
        "/api/auth/passkey/generate-registration-options",
        "/api/auth/passkey/generate-authenticate-options",
        "/api/auth/passkey/list-user-passkeys",
        "/api/auth/mobile-passkey",
        "/api/auth/mobile-passkey.css",
        "/api/auth/mobile-passkey.js",
    ] {
        let response = get_cookie(&router, path, None).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(body_json(response).await["code"], "NOT_FOUND", "{path}");
    }
    for path in [
        "/api/auth/passkey/verify-registration",
        "/api/auth/passkey/verify-authentication",
        "/api/auth/sign-in/passkey",
        "/api/auth/passkey/delete-passkey",
        "/api/auth/passkey/update-passkey",
        "/api/auth/mobile-passkey/start",
        "/api/auth/mobile-passkey/exchange",
    ] {
        let response = post_json(&router, path, json!({})).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(body_json(response).await["code"], "NOT_FOUND", "{path}");
    }
    assert!(store.passkey_service().config().is_none());
    assert_eq!(
        store
            .insert_passkey_credential(record.clone())
            .await
            .unwrap_err()
            .code,
        "NOT_FOUND"
    );
    assert_eq!(
        store
            .sign_in_with_passkey(&record, 1, now)
            .await
            .map(|_| ())
            .unwrap_err()
            .code,
        "NOT_FOUND"
    );
    if let Some(pg) = &store.pg {
        assert_eq!(
            pg.insert_passkey(&record).await.unwrap_err().code,
            "NOT_FOUND"
        );
        assert_eq!(
            pg.sign_in_with_passkey(&record, 1, now)
                .await
                .map(|_| ())
                .unwrap_err()
                .code,
            "NOT_FOUND"
        );
    }
    let capabilities = body_json(get_cookie(&router, "/api/auth/capabilities", None).await).await;
    assert_eq!(capabilities["passkeyRpId"], Value::Null);
    assert_eq!(capabilities["passkeySignInUrl"], Value::Null);
    for capability in ["passwordAuth", "passwordReset", "emailCode"] {
        assert_eq!(capabilities[capability], false, "{capability}");
    }

    for error in [
        store
            .sign_up(MISSING_EMAIL, PASSWORD, None, now)
            .await
            .map(|_| ())
            .unwrap_err(),
        store
            .sign_in(EMAIL, PASSWORD, now)
            .await
            .map(|_| ())
            .unwrap_err(),
        store.issue_otp(EMAIL, now).await.map(|_| ()).unwrap_err(),
        store
            .verify_otp(EMAIL, &otp, None, now)
            .await
            .map(|_| ())
            .unwrap_err(),
        store
            .request_password_reset(EMAIL, now)
            .await
            .map(|_| ())
            .unwrap_err(),
        store
            .reset_password(&reset, NEW_PASSWORD, now)
            .await
            .map(|_| ())
            .unwrap_err(),
    ] {
        assert_eq!(error.code, "PASSWORD_AUTH_DISABLED");
    }

    if let Some(pg) = &store.pg {
        for error in [
            pg.sign_up(MISSING_EMAIL, PASSWORD, None, now)
                .await
                .map(|_| ())
                .unwrap_err(),
            pg.sign_in(EMAIL, PASSWORD, now)
                .await
                .map(|_| ())
                .unwrap_err(),
            pg.issue_otp(EMAIL, now).await.map(|_| ()).unwrap_err(),
            pg.verify_otp(EMAIL, &otp, None, now)
                .await
                .map(|_| ())
                .unwrap_err(),
            pg.request_password_reset(EMAIL, now)
                .await
                .map(|_| ())
                .unwrap_err(),
            pg.reset_password(&reset, NEW_PASSWORD, now)
                .await
                .map(|_| ())
                .unwrap_err(),
        ] {
            assert_eq!(error.code, "PASSWORD_AUTH_DISABLED");
        }
    }
    let gateway = Arc::new(FixtureProvider::default());
    let router = app(with_social(store, gateway.clone(), false));
    let sso = social_callback(
        &router,
        &gateway,
        "oidc",
        "new-subject",
        MISSING_EMAIL,
        true,
    )
    .await;
    assert_social_result(&sso, None);
}

#[tokio::test]
async fn password_disabled_in_memory() {
    password_disabled(AuthStore::new_in_memory()).await;
}

pub(super) async fn add_credentials(store: &AuthStore, user: &UserRecord, now: i64) {
    assert!(
        store
            .insert_passkey_credential(CredentialRecord {
                id: format!("passkey_{}", user.id),
                name: None,
                user_id: user.id.clone(),
                credential_id: format!("credential_{}", user.id),
                public_key: vec![1, 2, 3],
                counter: 0,
                device_type: "singleDevice".into(),
                backed_up: false,
                transports: String::new(),
                aaguid: None,
                created_at_unix: now,
                updated_at_unix: now,
                native: None,
            })
            .await
            .unwrap()
    );
    store
        .link_oauth_account(OauthAccountRecord {
            provider_id: "oidc".into(),
            account_id: user.id.clone(),
            user_id: user.id.clone(),
            access_token: None,
            refresh_token: None,
            id_token: None,
            scope: None,
            created_at_unix: now,
            updated_at_unix: now,
        })
        .await
        .unwrap();
}

async fn add_related_records(pool: &sqlx::PgPool, user_id: &str) {
    // Parent rows the real foreign keys require for the fixture ids below.
    sqlx::raw_sql(
        "INSERT INTO organization (id, slug, name, \"createdAt\") \
             VALUES ('org', 'org', 'Org', now()) ON CONFLICT DO NOTHING; \
         INSERT INTO spaces (id, \"organizationId\", name) \
             VALUES ('space', 'org', 'Space') ON CONFLICT DO NOTHING",
    )
    .execute(pool)
    .await
    .unwrap();
    for sql in [
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
           VALUES ('bot', 'space', $1, 'Bot', 'blue', now()) ON CONFLICT DO NOTHING"#,
        r#"INSERT INTO pages (id, "spaceId", "userId", title)
           VALUES ('page', 'space', $1, 'Page') ON CONFLICT DO NOTHING"#,
    ] {
        sqlx::query(sql).bind(user_id).execute(pool).await.unwrap();
    }
    for sql in [
        r#"INSERT INTO "user_devices" ("id", "userId", "name", "platform", "tokenHash")
           VALUES ($1, $1, 'Example', 'test', $1)"#,
        r#"INSERT INTO "page_apps" ("id", "pageId", "userId", "spaceId", "tokenHash")
           VALUES ($1, 'page', $1, 'space', $1)"#,
        r#"INSERT INTO "messaging_identities" ("id", "provider", "address", "userId", "spaceId", "botId", "updatedAt")
           VALUES ($1, 'test', $1, $1, 'space', 'bot', now())"#,
        r#"INSERT INTO "messaging_link_codes" ("id", "code", "userId", "spaceId", "botId", "expiresAt")
           VALUES ($1, $1, $1, 'space', 'bot', now() + interval '1 hour')"#,
    ] {
        sqlx::query(sql).bind(user_id).execute(pool).await.unwrap();
    }
}

async fn add_api_key(pool: &sqlx::PgPool, user_id: &str, phase: &str, now: i64) -> String {
    use rakazo_auth::api_keys::{API_KEY_ENTROPY_BYTES, create_api_key};

    let id = format!("key_{user_id}_{phase}");
    let mut entropy = [0; API_KEY_ENTROPY_BYTES];
    getrandom::fill(&mut entropy).expect("fixture key entropy");
    let key =
        create_api_key(&id, user_id, "Fixture", &entropy, now * 1000, None).expect("fixture key");
    rakazo_db::ApiKeyRepository::new(pool.clone())
        .create(&key.record)
        .await
        .expect("insert fixture key");
    id
}

async fn assert_related_records(
    pool: &sqlx::PgPool,
    user_id: &str,
    retain_unproven_records: bool,
    retain_page_apps: bool,
) {
    let (device, page_app, identity, link_code) = sqlx::query_as::<_, (bool, bool, bool, bool)>(
        r#"SELECT
           EXISTS (SELECT 1 FROM "user_devices" WHERE "userId" = $1 AND "revokedAt" IS NULL),
           EXISTS (SELECT 1 FROM "page_apps" WHERE "userId" = $1),
           EXISTS (SELECT 1 FROM "messaging_identities" WHERE "userId" = $1),
           EXISTS (SELECT 1 FROM "messaging_link_codes" WHERE "userId" = $1)"#,
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(device, retain_unproven_records);
    assert_eq!(page_app, retain_page_apps);
    assert_eq!(identity, retain_unproven_records);
    assert_eq!(link_code, retain_unproven_records);
}

pub(super) async fn mailbox_proof_credentials(store: AuthStore) {
    let store = store.with_signup_policy(true, vec![]);
    let now = now_unix();
    for (method, previously_verified) in [
        ("code", false),
        ("link", false),
        ("reset", false),
        ("code", true),
        ("reset", true),
    ] {
        let email = format!("{method}-{previously_verified}@example.test");
        let (user, old_token, _) = store.sign_up(&email, PASSWORD, None, now).await.unwrap();
        add_credentials(&store, &user, now).await;
        let key_before = if let Some(pg) = &store.pg {
            add_related_records(pg.pool(), &user.id).await;
            Some(add_api_key(pg.pool(), &user.id, "before", now).await)
        } else {
            None
        };
        if previously_verified {
            store
                .update_user_fields(&user.id, None, Some(true), None, None, now)
                .await
                .unwrap();
        }
        let mut new_token = None;
        match method {
            "code" => {
                let code = store.issue_otp(&email, now).await.unwrap();
                let (verified, token, _) =
                    store.verify_otp(&email, &code, None, now).await.unwrap();
                assert!(verified.email_verified);
                new_token = Some(token);
            }
            "link" => {
                let path = proof_path(&store, &user, now).await;
                let router = app(store.clone());
                for _ in 0..2 {
                    let cookie =
                        format!("better-auth.session_token={}", store.sign_token(&old_token));
                    let response = get_cookie(&router, &path, Some(&cookie)).await;
                    assert_eq!(response.status(), StatusCode::FOUND);
                    assert!(!response.headers().contains_key(header::SET_COOKIE));
                }
            }
            "reset" => {
                let reset = store
                    .request_password_reset(&email, now)
                    .await
                    .unwrap()
                    .unwrap();
                store
                    .reset_password(&reset, NEW_PASSWORD, now)
                    .await
                    .unwrap();
                assert!(store.reset_password(&reset, PASSWORD, now).await.is_err());
                assert!(store.sign_in(&email, NEW_PASSWORD, now).await.is_ok());
            }
            _ => unreachable!(),
        }
        let verified = store.get_user_by_id(&user.id).await.unwrap().unwrap();
        assert!(verified.email_verified);
        assert_eq!(
            verified.password_hash.is_some(),
            previously_verified || method == "reset" || method == "link"
        );
        assert_eq!(
            store.passkey_list_for_user(&user.id).await.unwrap().len(),
            usize::from(previously_verified || method == "link")
        );
        assert_eq!(
            store
                .oauth_accounts_for_user(&user.id)
                .await
                .unwrap()
                .iter()
                // PostgreSQL keeps the password in the same table as linked providers.
                .filter(|account| account.provider_id != "credential")
                .count(),
            usize::from(previously_verified || method == "link"),
            "{method}, previously verified: {previously_verified}"
        );
        assert_eq!(
            store
                .resolve_session_token(&old_token, now)
                .await
                .unwrap()
                .is_some(),
            method == "link" || (previously_verified && method == "code")
        );
        if let Some(pg) = &store.pg {
            assert_related_records(
                pg.pool(),
                &user.id,
                previously_verified || method == "link",
                method == "link" || (previously_verified && method == "code"),
            )
            .await;
            let after = add_api_key(pg.pool(), &user.id, "after", now).await;
            let code = store.issue_otp(&email, now).await.unwrap();
            store.verify_otp(&email, &code, None, now).await.unwrap();
            let keys = rakazo_db::ApiKeyRepository::new(pg.pool().clone())
                .list_for_reference(&user.id)
                .await
                .unwrap();
            assert!(keys.iter().any(|key| key.id == after));
            let before = key_before.expect("fixture key before proof");
            assert_eq!(
                keys.iter().any(|key| key.id == before),
                previously_verified || method == "link"
            );
        }
        if let Some(token) = new_token {
            assert!(
                store
                    .resolve_session_token(&token, now)
                    .await
                    .unwrap()
                    .is_some()
            );
        }
    }
}

async fn proof_path(store: &AuthStore, user: &UserRecord, issued_at: i64) -> String {
    // Seed the same opaque verification record as the delivery path.
    let token = rakazo_auth::random_b64url_token().unwrap();
    let identifier = format!(
        "email-verification-{}",
        rakazo_auth::hash_session_token(&token)
    );
    store
        .create_verification(
            &identifier,
            &json!([user.id, user.email]).to_string(),
            (issued_at + 3600) * 1000,
            issued_at * 1000,
        )
        .await
        .unwrap();
    format!("/api/auth/verify-email?token={token}")
}

#[tokio::test]
async fn mailbox_proof_credentials_in_memory() {
    mailbox_proof_credentials(AuthStore::new_in_memory()).await;
}

pub(super) async fn passkey_rename_requires_live_session(store: AuthStore) {
    let store = store.with_signup_policy(true, vec![]);
    let now = now_unix();
    let (user, token, session) = store.sign_up(EMAIL, PASSWORD, None, now).await.unwrap();
    add_credentials(&store, &user, now).await;
    let id = format!("passkey_{}", user.id);
    let renamed = store.rename_passkey(&id, "Current name", &session, now)
        .await.unwrap().unwrap();
    assert_eq!(renamed.name.as_deref(), Some("Current name"));
    store.sign_out(&token).await.unwrap();

    let refused = store.rename_passkey(&id, "New name", &session, now).await;
    assert_eq!(refused.unwrap_err().code, "UNAUTHORIZED");
    let stored = store.passkey_by_id(&id).await.unwrap().unwrap();
    assert_eq!(stored.name.as_deref(), Some("Current name"));
}

#[tokio::test]
async fn passkey_rename_requires_live_session_in_memory() {
    passkey_rename_requires_live_session(AuthStore::new_in_memory()).await;
}

pub(super) async fn passkey_rename_requires_owner(store: AuthStore) {
    let store = store.with_signup_policy(true, vec![]);
    let now = now_unix();
    let (owner, _, _) = store.sign_up(EMAIL, PASSWORD, None, now).await.unwrap();
    add_credentials(&store, &owner, now).await;
    let (_, _, other) = store.sign_up("other@example.test", PASSWORD, None, now).await.unwrap();
    let id = format!("passkey_{}", owner.id);

    let refused = store.rename_passkey(&id, "Taken", &other, now).await;
    assert!(!matches!(refused, Ok(Some(_))));
    let stored = store.passkey_by_id(&id).await.unwrap().unwrap();
    assert_eq!(stored.name, None);
}

#[tokio::test]
async fn passkey_rename_requires_owner_in_memory() {
    passkey_rename_requires_owner(AuthStore::new_in_memory()).await;
}

pub(super) async fn existing_accounts_follow_policy(store: AuthStore) {
    let now = now_unix();
    let plus = "team+events@example.test";
    let (user, token, _) = store.sign_up(plus, PASSWORD, None, now).await.unwrap();
    let wrong_code_store = store.clone().with_signup_policy(false, vec![]);
    let code = wrong_code_store.issue_otp(plus, now).await.unwrap();
    let wrong = if code == "000000" { "111111" } else { "000000" };
    for _ in 0..3 {
        let known = wrong_code_store
            .verify_otp(plus, wrong, None, now)
            .await
            .map(|_| ())
            .unwrap_err();
        let unknown = wrong_code_store
            .verify_otp(MISSING_EMAIL, wrong, None, now)
            .await
            .map(|_| ())
            .unwrap_err();
        assert_eq!((known.status, known.code), (unknown.status, unknown.code));
    }
    assert!(
        wrong_code_store
            .verify_otp(plus, &code, None, now)
            .await
            .is_err()
    );

    let restricted = store.with_signup_policy(false, vec!["@other.test".into()]);
    assert!(
        restricted
            .resolve_session_token(&token, now)
            .await
            .unwrap()
            .is_none()
    );
    let issue = restricted
        .create_session_for_user(&user.id, now)
        .await
        .map(|_| ())
        .unwrap_err();
    assert_eq!(issue.code, "EMAIL_VERIFICATION_REQUIRED");

    let code = restricted.issue_otp(plus, now).await.unwrap();
    let (user, token, _) = restricted.verify_otp(plus, &code, None, now).await.unwrap();
    assert!(user.email_verified);
    assert!(
        restricted
            .resolve_session_token(&token, now)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        restricted
            .issue_otp(INVALID_EMAIL, now)
            .await
            .map(|_| ())
            .unwrap_err()
            .code,
        "INVALID_EMAIL"
    );
    restricted
        .set_user_active(&user.id, false, now)
        .await
        .unwrap();
    let code = restricted.issue_otp(plus, now).await.unwrap();
    assert_eq!(
        restricted
            .verify_otp(plus, &code, None, now)
            .await
            .map(|_| ())
            .unwrap_err()
            .code,
        "ACCOUNT_DEACTIVATED"
    );
}

#[tokio::test]
async fn existing_accounts_follow_policy_in_memory() {
    existing_accounts_follow_policy(AuthStore::new_in_memory()).await;
}

pub(super) async fn verification_link_is_bound_to_current_email(store: AuthStore) {
    let now = now_unix();
    let (user, token, _) = store.sign_up(EMAIL, PASSWORD, None, now).await.unwrap();
    let expired = proof_path(&store, &user, now - 7200).await;
    let previous_address = proof_path(&store, &user, now).await;
    let reset = store
        .request_password_reset(EMAIL, now)
        .await
        .unwrap()
        .unwrap();
    let router = app(store.clone());
    let session_cookie = format!("better-auth.session_token={}", store.sign_token(&token));
    let expired = get_cookie(&router, &expired, Some(&session_cookie)).await;
    assert_eq!(expired.status(), StatusCode::FOUND);
    store
        .update_user_fields(
            &user.id,
            Some("changed@example.test"),
            None,
            None,
            None,
            now,
        )
        .await
        .unwrap()
        .unwrap();
    let stale = get_cookie(&router, &previous_address, Some(&session_cookie)).await;
    let unknown = get_cookie(&router, "/api/auth/verify-email?token=unknown", None).await;
    assert_eq!(stale.status(), StatusCode::FOUND);
    assert!(stale.headers()[header::LOCATION] == unknown.headers()[header::LOCATION]);
    assert!(expired.headers()[header::LOCATION] == unknown.headers()[header::LOCATION]);
    assert_eq!(
        store
            .reset_password(&reset, NEW_PASSWORD, now)
            .await
            .map(|_| ())
            .unwrap_err()
            .code,
        "INVALID_TOKEN"
    );
    let current = store.get_user_by_id(&user.id).await.unwrap().unwrap();
    assert!(!current.email_verified);
    assert!(
        store
            .resolve_session_token(&token, now)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn verification_link_is_bound_to_current_email_in_memory() {
    verification_link_is_bound_to_current_email(AuthStore::new_in_memory()).await;
}

pub(super) async fn directory_claim_requires_unused_account(store: AuthStore) {
    let gateway = Arc::new(FixtureProvider::default());
    let store = with_social(store, gateway.clone(), false)
        .with_signup_policy(false, vec![])
        .with_scim_token(Some(SCIM_TOKEN.into()));
    let router = app(store.clone());
    assert_eq!(
        directory_post(&router, EMAIL, SCIM_TOKEN, true)
            .await
            .status(),
        StatusCode::CREATED
    );
    let now = now_unix();
    let code = store.issue_otp(EMAIL, now).await.unwrap();
    let (_, token, _) = store.verify_otp(EMAIL, &code, None, now).await.unwrap();
    store.sign_out(&token).await.unwrap();
    let sso = social_callback(&router, &gateway, "oidc", "subject", EMAIL, true).await;
    assert_social_result(&sso, Some("account_not_linked"));
}

#[tokio::test]
async fn directory_claim_requires_unused_account_in_memory() {
    directory_claim_requires_unused_account(AuthStore::new_in_memory()).await;
}

pub(super) async fn directory_link_keeps_existing_sign_in_methods(store: AuthStore) {
    let gateway = Arc::new(FixtureProvider::default());
    let store = with_social(store, gateway.clone(), false)
        .with_signup_policy(true, vec![])
        .with_scim_token(Some(SCIM_TOKEN.into()));
    let router = app(store.clone());
    let now = now_unix();
    for (email, has_password) in [(EMAIL, true), ("passwordless@example.test", false)] {
        let (user, token, _) = store.sign_up(email, PASSWORD, None, now).await.unwrap();
        store.sign_out(&token).await.unwrap();
        if has_password {
            store
                .update_user_fields(&user.id, None, Some(true), None, None, now)
                .await
                .unwrap()
                .unwrap();
        } else {
            let code = store.issue_otp(email, now).await.unwrap();
            let (_, token, _) = store.verify_otp(email, &code, None, now).await.unwrap();
            store.sign_out(&token).await.unwrap();
        }
        assert_eq!(
            directory_post(&router, email, SCIM_TOKEN, true).await.status(),
            StatusCode::CREATED
        );
        let linked = social_callback(&router, &gateway, "oidc", email, email, true).await;
        assert_social_result(&linked, Some("account_not_linked"));
    }

    let directory_email = "directory-password@example.test";
    assert_eq!(
        directory_post(&router, directory_email, SCIM_TOKEN, true).await.status(),
        StatusCode::CREATED
    );
    let reset = store.request_password_reset(directory_email, now).await.unwrap().unwrap();
    store.reset_password(&reset, PASSWORD, now).await.unwrap();
    let response = social_callback(&router, &gateway, "oidc", "directory-subject", directory_email, true).await;
    assert_social_result(&response, Some("account_not_linked"));
}

#[tokio::test]
async fn directory_link_keeps_existing_sign_in_methods_in_memory() {
    directory_link_keeps_existing_sign_in_methods(AuthStore::new_in_memory()).await;
}

pub(super) async fn oidc_session_bypass(store: AuthStore) {
    let gateway = Arc::new(FixtureProvider::default());
    let store = with_social(
        store.with_signup_policy(true, vec!["@other.test".into()]),
        gateway.clone(),
        true,
    );
    let router = app(store.clone());
    let sso = social_callback(&router, &gateway, "oidc", "subject", EMAIL, false).await;
    assert_social_result(&sso, None);
    let token = sso.headers()["set-auth-token"].to_str().unwrap();
    let now = now_unix();
    let (user, _) = store
        .resolve_session_token(token, now)
        .await
        .unwrap()
        .unwrap();
    assert!(!user.email_verified);
    let error = store
        .create_session_for_user(&user.id, now)
        .await
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.code, "EMAIL_VERIFICATION_REQUIRED");

    let mut oidc = store.oidc_config().unwrap();
    oidc.allow_signup_bypass = false;
    let store = store.with_oidc_config(Some(oidc));
    assert!(
        store
            .resolve_session_token(token, now)
            .await
            .unwrap()
            .is_none()
    );
    let sso = social_callback(&router, &gateway, "oidc", "subject", EMAIL, false).await;
    assert_social_result(&sso, Some("EMAIL_VERIFICATION_REQUIRED"));
}

#[tokio::test]
async fn oidc_session_bypass_in_memory() {
    oidc_session_bypass(AuthStore::new_in_memory()).await;
}

pub(super) async fn oidc_verification_downgrade(store: AuthStore) {
    let gateway = Arc::new(FixtureProvider::default());
    let store = with_social(
        store.with_signup_policy(true, vec!["@example.test".into()]),
        gateway.clone(),
        false,
    );
    let router = app(store.clone());
    let first = social_callback(&router, &gateway, "oidc", "subject", EMAIL, true).await;
    assert_social_result(&first, None);
    let token = first.headers()["set-auth-token"].to_str().unwrap();
    let now = now_unix();
    let (user, _) = store
        .resolve_session_token(token, now)
        .await
        .unwrap()
        .unwrap();
    assert!(user.email_verified);

    let unverified = social_callback(&router, &gateway, "oidc", "subject", EMAIL, false).await;
    assert_social_result(&unverified, Some("EMAIL_VERIFICATION_REQUIRED"));
    assert!(
        store
            .resolve_session_token(token, now)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !store
            .get_user_by_id(&user.id)
            .await
            .unwrap()
            .unwrap()
            .email_verified
    );
}

#[tokio::test]
async fn oidc_verification_downgrade_in_memory() {
    oidc_verification_downgrade(AuthStore::new_in_memory()).await;
}

pub(super) async fn linked_oidc_accepts_directory_address(store: AuthStore) {
    let gateway = Arc::new(FixtureProvider::default());
    let store = with_social(store, gateway.clone(), false).with_signup_policy(true, vec![]);
    let router = app(store.clone());
    let first = social_callback(&router, &gateway, "oidc", "directory-user", EMAIL, true).await;
    assert_social_result(&first, None);

    let local_address = "directory-user@workgroup";
    let unlinked =
        social_callback(&router, &gateway, "oidc", "new-user", local_address, true).await;
    assert_social_result(&unlinked, Some("email_not_found"));
    let linked = social_callback(
        &router,
        &gateway,
        "oidc",
        "directory-user",
        local_address,
        true,
    )
    .await;
    assert_social_result(&linked, None);
    let user = store.users_by_email_matches(local_address).await.unwrap();
    assert_eq!(user.len(), 1);
    assert!(user[0].email_verified);
}

#[tokio::test]
async fn linked_oidc_accepts_directory_address_in_memory() {
    linked_oidc_accepts_directory_address(AuthStore::new_in_memory()).await;
}

#[tokio::test]
async fn social_callback_targets_use_the_same_origin_policy() {
    let gateway = Arc::new(FixtureProvider::default());
    let router = app(with_social(AuthStore::new_in_memory(), gateway, false));
    for field in ["callbackURL", "errorCallbackURL", "newUserCallbackURL"] {
        for value in [
            "//outside.example.test/app",
            "/%2Foutside.example.test/app",
            "https://name@rakazo.example.test",
        ] {
            let mut body = json!({ "provider": "oidc", "disableRedirect": true });
            body[field] = json!(value);
            let response = post_json(&router, "/api/auth/sign-in/social", body).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{field}");
            assert_eq!(body_json(response).await["code"], "INVALID_CALLBACK_URL");
        }
        for value in [
            "/app?tab=account#top",
            APP_ORIGIN,
            "rakazo://sso",
            "rakazo-exact://sign-in",
        ] {
            let mut body = json!({ "provider": "oidc", "disableRedirect": true });
            body[field] = json!(value);
            let response = post_json(&router, "/api/auth/sign-in/social", body).await;
            assert_eq!(response.status(), StatusCode::OK, "{field}");
        }
    }
}
