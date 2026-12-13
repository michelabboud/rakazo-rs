use super::*;
use crate::auth_routes::AuthError;

use crate::pg_test_schema::with_schema as with_registration_schema;

fn postgres_store(pool: &sqlx::PgPool) -> AuthStore {
    AuthStore::new_in_memory().with_pg_backend(Arc::new(crate::auth_store_pg::PgAuthStore::new(
        pool.clone(),
    )))
}

#[path = "auth_registration_pg_key_tests.rs"]
mod api_keys;

#[tokio::test]
async fn unavailable_email_lookup_returns_fixed_storage_error_to_sign_in_callers() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/auth_test")
        .unwrap();
    pool.close().await;
    let store = postgres_store(&pool).with_signup_policy(true, vec![]);
    let expected = AuthError::internal("Authentication storage operation failed");
    let now = now_unix();
    assert_eq!(
        store.sign_in("ada@example.test", "test-password", now).await.unwrap_err(),
        expected,
    );
    assert_eq!(store.issue_otp("ada@example.test", now).await.unwrap_err(), expected);
    assert_eq!(store.request_password_reset("ada@example.test", now).await.unwrap_err(), expected);
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_repeat_password_signup_keeps_browser_proof() {
    with_registration_schema(async |pool| {
        cookies::repeat_password_signup_keeps_browser_proof(postgres_store(&pool)).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_signup_cookie_matches_base_scheme() {
    for https in [false, true] {
        with_registration_schema(async |pool| {
            cookies::signup_cookie_matches_base_scheme(postgres_store(&pool), https).await;
        })
        .await;
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_directory_link_keeps_existing_sign_in_methods() {
    with_registration_schema(async |pool| {
        policy::directory_link_keeps_existing_sign_in_methods(postgres_store(&pool)).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_directory_created_account_can_sign_in() {
    with_registration_schema(async |pool| {
        directory_provisioned_account_can_sign_in(postgres_store(&pool)).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_password_disabled() {
    with_registration_schema(async |pool| policy::password_disabled(postgres_store(&pool)).await)
        .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_mailbox_proof_credentials() {
    with_registration_schema(async |pool| {
        policy::mailbox_proof_credentials(postgres_store(&pool)).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_passkey_rename_requires_live_session() {
    with_registration_schema(async |pool| {
        policy::passkey_rename_requires_live_session(postgres_store(&pool)).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_existing_accounts_follow_policy() {
    with_registration_schema(async |pool| {
        policy::existing_accounts_follow_policy(postgres_store(&pool)).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_verification_link_is_bound_to_current_email() {
    with_registration_schema(async |pool| {
        policy::verification_link_is_bound_to_current_email(postgres_store(&pool)).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_directory_claim_requires_unused_account() {
    with_registration_schema(async |pool| {
        policy::directory_claim_requires_unused_account(postgres_store(&pool)).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_oidc_session_bypass() {
    with_registration_schema(async |pool| {
        policy::oidc_session_bypass(postgres_store(&pool)).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_directory_claim_refuses_a_home_in_use() {
    with_registration_schema(async |pool| {
        let gateway = Arc::new(FixtureProvider::default());
        let store = with_social(postgres_store(&pool), gateway.clone(), false)
            .with_signup_policy(false, vec![])
            .with_scim_token(Some(SCIM_TOKEN.into()));
        let router = app(store.clone());
        let created = directory_post(&router, EMAIL, SCIM_TOKEN, true).await;
        assert_eq!(created.status(), StatusCode::CREATED);
        let user = store.users_by_email_matches(EMAIL).await.unwrap().remove(0);
        sqlx::query(r#"INSERT INTO "bots" ("id", "spaceId", "userId", "name", "color", "updatedAt")
            VALUES ('fixture-bot', 'space_' || $1, $1, 'Fixture bot', '#2563eb', now())"#)
            .bind(&user.id)
            .execute(&pool)
            .await
            .unwrap();
        let refused = social_callback(&router, &gateway, "oidc", "subject", EMAIL, true).await;
        assert_social_result(&refused, Some("account_not_linked"));

        sqlx::query(r#"DELETE FROM "bots" WHERE "userId" = $1"#)
            .bind(&user.id)
            .execute(&pool)
            .await
            .unwrap();
        let accepted = social_callback(&router, &gateway, "oidc", "subject", EMAIL, true).await;
        assert_social_result(&accepted, None);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_legacy_directory_account_can_sign_in_once() {
    with_registration_schema(async |pool| {
        let gateway = Arc::new(FixtureProvider::default());
        let other_gateway = Arc::new(FixtureProvider::default());
        let sso_only = |gateway| {
            let mut store = postgres_store(&pool);
            store.signup_policy = SignupPolicy::read(|key| match key {
                "AUTH_PASSWORD_ENABLED" => Ok("false".into()),
                _ => Err(VarError::NotPresent),
            })
            .unwrap();
            with_social(store.with_signup_policy(false, vec![]), gateway, false)
                .with_scim_token(Some(SCIM_TOKEN.into()))
        };
        let store = sso_only(gateway.clone());
        let router = app(store.clone());
        let other = app(sso_only(other_gateway.clone()));
        assert_eq!(
            directory_post(&router, EMAIL, SCIM_TOKEN, true)
                .await
                .status(),
            StatusCode::CREATED
        );
        let user = store.users_by_email_matches(EMAIL).await.unwrap().remove(0);
        store
            .delete_verification(&format!("directory-first-sign-in:{}", user.id))
            .await
            .unwrap();
        let (one, two) = tokio::join!(
            social_callback(&router, &gateway, "oidc", "subject", EMAIL, true),
            social_callback(
                &other,
                &other_gateway,
                "oidc",
                "second-subject",
                EMAIL,
                true
            ),
        );
        let (winner, refused) = if one.headers().contains_key("set-auth-token") {
            (one, two)
        } else {
            (two, one)
        };
        assert_social_result(&winner, None);
        assert_social_result(&refused, Some("account_not_linked"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_oidc_verification_downgrade() {
    with_registration_schema(async |pool| {
        policy::oidc_verification_downgrade(postgres_store(&pool)).await;
    })
    .await;
}

async fn persisted_users(pool: &sqlx::PgPool, email: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE "email" = $1"#)
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap()
}


async fn persisted_homes(pool: &sqlx::PgPool, email: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM "user" u
        JOIN "spaces" s ON s."id" = 'space_' || u."id" AND s."createdByUserId" = u."id"
        JOIN "organization" o ON o."id" = s."organizationId"
        JOIN "member" m ON m."organizationId" = o."id" AND m."userId" = u."id"
        JOIN "space_members" sm ON sm."spaceId" = s."id" AND sm."userId" = u."id"
        WHERE u."email" = $1 AND s."isDefault" AND m."role" = 'owner' AND sm."role" = 'owner'"#)
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_password_and_code_registration() {
    with_registration_schema(async |pool| {
        let open = postgres_store(&pool).with_signup_policy(true, vec![]);
        let stale_code = open.issue_otp(EMAIL, now_unix()).await.unwrap();
        for (enabled, allowlist, expected_code) in [
            (false, vec![], "REGISTRATION_CLOSED"),
            (true, vec!["@approved.test".into()], "EMAIL_NOT_ALLOWED"),
        ] {
            let store = postgres_store(&pool).with_signup_policy(enabled, allowlist);
            let pg = store.pg.as_ref().unwrap();
            let result = pg.sign_up(EMAIL, PASSWORD, None, now_unix()).await;
            let Err(error) = result else {
                panic!("expected password registration refusal");
            };
            assert_eq!(error.code, expected_code);
            let result = pg.verify_otp(EMAIL, &stale_code, None, now_unix()).await;
            let Err(error) = result else {
                panic!("expected email code registration refusal");
            };
            assert_eq!(error.code, "INVALID_OTP");

            let mailer = EmulatorEmail::new();
            let router = app_with_mailer(store.clone(), Arc::new(mailer.clone()));
            let response = post_json(&router, PASSWORD_SIGNUP, signup_body(EMAIL)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            assert_eq!(body_json(response).await["code"], expected_code);
            let response = post_json(&router, OTP_ISSUE, otp_request(EMAIL)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(body_json(response).await, json!({ "success": true }));
            assert!(mailer.sent().is_empty());
            let response = post_json(
                &router,
                OTP_SIGNIN,
                json!({ "email": EMAIL, "otp": stale_code }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            assert_eq!(body_json(response).await["code"], "INVALID_OTP");
            assert_eq!(persisted_users(&pool, EMAIL).await, 0);
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>(r#"SELECT count(*) FROM "session""#)
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );

        let existing_password = "password@example.test";
        let signup = post_json(
            &app(open.clone()),
            PASSWORD_SIGNUP,
            signup_body(existing_password),
        )
        .await;
        assert_eq!(signup.status(), StatusCode::OK);
        let closed = app(open.clone().with_signup_policy(false, vec![]));
        assert_eq!(
            post_json(&closed, PASSWORD_SIGNIN, signup_body(existing_password))
                .await
                .status(),
            StatusCode::OK
        );

        let code = open.issue_otp(EMAIL, now_unix()).await.unwrap();
        let router = app(open.clone());
        let sign_in = || post_json(&router, OTP_SIGNIN, json!({ "email": EMAIL, "otp": code }));
        let (first, second) = tokio::join!(sign_in(), sign_in());
        let mut statuses = [first.status(), second.status()];
        statuses.sort_unstable();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::BAD_REQUEST]);
        assert_eq!(persisted_users(&pool, EMAIL).await, 1);
        assert_eq!(persisted_homes(&pool, EMAIL).await, 1);
        otp_signin_flow(open.clone().with_signup_policy(false, vec![]), EMAIL).await;

        let restricted = open
            .clone()
            .with_signup_policy(true, vec!["@approved.test".into()]);
        otp_signin_flow(restricted.clone(), "code@approved.test").await;
        password_verification_flow(restricted, "password@approved.test", true).await;
        password_verification_flow(open, "password@public.test", false).await;
        assert_eq!(persisted_users(&pool, "password@approved.test").await, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_social_and_directory_registration() {
    with_registration_schema(async |pool| {
        let gateway = Arc::new(FixtureProvider::default());
        for (enabled, allowlist, bypass, expected, address) in [
            (true, vec![], false, None, "open@example.test"),
            (
                false,
                vec![],
                true,
                Some("REGISTRATION_CLOSED"),
                "closed@example.test",
            ),
            (
                true,
                vec!["listed@example.test".into()],
                false,
                None,
                "listed@example.test",
            ),
            (
                true,
                vec!["@approved.test".into()],
                false,
                Some("EMAIL_NOT_ALLOWED"),
                "unlisted@example.test",
            ),
            (
                true,
                vec!["@approved.test".into()],
                true,
                None,
                "bypass@example.test",
            ),
        ] {
            let store = with_social(postgres_store(&pool), gateway.clone(), bypass)
                .with_signup_policy(enabled, allowlist);
            let response =
                social_callback(&app(store), &gateway, "oidc", address, address, true).await;
            assert_social_result(&response, expected);
            assert_eq!(
                persisted_users(&pool, address).await,
                i64::from(expected.is_none())
            );
            assert_eq!(persisted_homes(&pool, address).await, i64::from(expected.is_none()));
        }

        let store = postgres_store(&pool)
            .with_signup_policy(false, vec!["@approved.test".into()])
            .with_scim_token(Some(SCIM_TOKEN.into()));
        let router = app(store.clone());
        assert_eq!(
            directory_post(&router, EMAIL, "invalid", true)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(persisted_users(&pool, EMAIL).await, 0);
        let created = directory_post(&router, EMAIL, SCIM_TOKEN, false).await;
        assert_eq!(created.status(), StatusCode::CREATED);
        assert!(!created.headers().contains_key(header::SET_COOKIE));
        let user = store
            .users_by_email_matches(EMAIL)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(user.is_deactivated());
        let sessions: i64 =
            sqlx::query_scalar(r#"SELECT count(*) FROM "session" WHERE "userId" = $1"#)
                .bind(&user.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(sessions, 0);
        assert_eq!(persisted_users(&pool, EMAIL).await, 1);
        assert_eq!(persisted_homes(&pool, EMAIL).await, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_home_write_failure_rolls_back_account_registration() {
    with_registration_schema(async |pool| {
        sqlx::query(r#"ALTER TABLE "space_members" ADD CONSTRAINT fixture_role CHECK ("role" <> 'owner')"#)
            .execute(&pool)
            .await
            .unwrap();

        let open = postgres_store(&pool).with_signup_policy(true, vec![]);
        let router = app(open.clone());
        let email = "password@example.test";
        let response = post_json(&router, PASSWORD_SIGNUP, signup_body(email)).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(persisted_users(&pool, email).await, 0);

        let email = "code@example.test";
        let code = open.issue_otp(email, now_unix()).await.unwrap();
        let otp_sign_in = || post_json(&router, OTP_SIGNIN, json!({ "email": email, "otp": code }));
        assert_eq!(otp_sign_in().await.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(persisted_users(&pool, email).await, 0);

        let gateway = Arc::new(FixtureProvider::default());
        let social = app(with_social(open.clone(), gateway.clone(), false));
        let social_email = "social@example.test";
        let response = social_callback(&social, &gateway, "oidc", "fixture", social_email, true).await;
        assert_social_result(&response, Some("unable_to_get_user_info"));
        assert_eq!(persisted_users(&pool, social_email).await, 0);

        let directory = app(open.with_scim_token(Some(SCIM_TOKEN.into())));
        let response = directory_post(&directory, EMAIL, SCIM_TOKEN, true).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(persisted_users(&pool, EMAIL).await, 0);

        let counts: (i64, i64, i64, i64, i64) = sqlx::query_as(r#"SELECT
            (SELECT count(*) FROM "organization"), (SELECT count(*) FROM "member"),
            (SELECT count(*) FROM "spaces"), (SELECT count(*) FROM "account"),
            (SELECT count(*) FROM "session")"#)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(counts, (0, 0, 0, 0, 0));

        sqlx::query(r#"ALTER TABLE "space_members" DROP CONSTRAINT fixture_role"#)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(otp_sign_in().await.status(), StatusCode::OK);
        assert_eq!(persisted_homes(&pool, email).await, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_reset_redirects() {
    with_registration_schema(async |pool| reset_redirects(postgres_store(&pool)).await).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_linked_oidc_accepts_directory_address() {
    with_registration_schema(async |pool| {
        policy::linked_oidc_accepts_directory_address(postgres_store(&pool)).await
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_passkey_challenge_is_consumed_once() {
    use rakazo_auth::{Ceremony, StoredChallenge};

    with_registration_schema(async |pool| {
        let store = postgres_store(&pool);
        let pg = store.pg.as_ref().unwrap();
        let now = now_unix();
        let test_challenge = |expires_at_unix| StoredChallenge {
            ceremony: Ceremony::Authentication,
            expected_challenge: "fixture-challenge".into(),
            user_id: String::new(),
            expires_at_unix,
        };
        pg.put_challenge("active", test_challenge(now + 3600), now)
            .await
            .unwrap();
        let (left, right) = tokio::join!(
            pg.consume_challenge("active", now),
            pg.consume_challenge("active", now),
        );
        let (left, right) = (left.unwrap(), right.unwrap());
        assert!(left.is_some() ^ right.is_some());
        assert_eq!(
            left.or(right).unwrap().expected_challenge,
            "fixture-challenge"
        );

        pg.put_challenge("expired", test_challenge(now - 3600), now - 7200)
            .await
            .unwrap();
        assert!(
            pg.consume_challenge("expired", now)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            pg.consume_challenge("expired", now - 7200)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            pg.consume_challenge("missing", now)
                .await
                .unwrap()
                .is_none()
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_passkey_rename_requires_owner() {
    with_registration_schema(async |pool| {
        policy::passkey_rename_requires_owner(postgres_store(&pool)).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_session_refresh_rechecks_revocation() {
    with_registration_schema(async |pool| {
        let store = postgres_store(&pool).with_signup_policy(true, vec![]);
        let now = now_unix();
        let (user, token, session) = store.sign_up(EMAIL, PASSWORD, None, now).await.unwrap();
        let due = now + crate::auth_store_pg::SESSION_UPDATE_AGE_SECONDS;
        let (mut revoke, pid) = api_keys::lock_account(&pool, &user.id).await;

        let refresh = store.resolve_session_token(&token, due);
        tokio::pin!(refresh);
        tokio::select! {
            _ = &mut refresh => panic!("session refresh completed before the revocation"),
            () = api_keys::wait_for_account_lock(&pool, pid, 1) => {}
        }
        sqlx::query(r#"DELETE FROM "session" WHERE "id" = $1"#)
            .bind(&session.id)
            .execute(&mut *revoke)
            .await
            .unwrap();
        revoke.commit().await.unwrap();

        assert!(refresh.await.unwrap().is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_directory_link_rechecks_address() {
    with_registration_schema(async |pool| {
        let store = postgres_store(&pool).with_signup_policy(true, vec![]);
        let now = now_unix();
        let code = store.issue_otp(EMAIL, now).await.unwrap();
        let (user, _, _) = store.verify_otp(EMAIL, &code, None, now).await.unwrap();
        // The directory request found this account before its address changed.
        let record = crate::auth_routes::ScimUserRecord {
            id: "scim_changed_address".into(),
            user_id: user.id.clone(),
            external_id: Some("directory-user".into()),
            user_name: EMAIL.into(),
            primary_email: EMAIL.into(),
            display_name: "Example".into(),
            given_name: None,
            family_name: None,
            active: true,
            created_at_ms: now * 1000,
            updated_at_ms: now * 1000,
        };
        sqlx::query(r#"UPDATE "user" SET "email" = 'moved@example.test' WHERE "id" = $1"#)
            .bind(&user.id)
            .execute(&pool)
            .await
            .unwrap();

        let refused = store.pg_backend().unwrap().scim_insert_user(&record, true).await;
        assert_eq!(refused.unwrap_err().code, "CONFLICT");
        let linked: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "scim_users""#)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(linked, 0);
    })
    .await;
}
