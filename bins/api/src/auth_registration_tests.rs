use std::{
    env::VarError,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    response::Response,
};
use rakazo_adapters::EmulatorEmail;
use rakazo_auth::{
    AppleProviderConfig, BuiltinSocialProvider, GoogleProviderConfig, OidcConfig, SocialAuthConfig,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use url::Url;

use super::{
    AuthStore, OAuthTokens, ResolvedProvider, SignupPolicy, SocialGateway, now_unix,
    tests::{
        TEST_JWKS_N, app, app_with_mailer, body_json, get_cookie, mint_fake_id_token, post_json,
        post_json_cookie, wait_for_auth_mail,
    },
};

const EMAIL: &str = "new@example.test";
const PASSWORD: &str = "correct horse 1";
const APP_ORIGIN: &str = "https://rakazo.example.test";
const SCIM_TOKEN: &str = "test-scim-credential-for-registration";

const PASSWORD_SIGNUP: &str = "/api/auth/sign-up/email";
const PASSWORD_SIGNIN: &str = "/api/auth/sign-in/email";
const OTP_ISSUE: &str = "/api/auth/email-otp/send-verification-otp";
const OTP_SIGNIN: &str = "/api/auth/sign-in/email-otp";

fn signup_body(email: &str) -> Value {
    json!({ "email": email, "password": PASSWORD, "name": "Example" })
}

fn otp_request(email: &str) -> Value {
    json!({ "email": email, "type": "sign-in" })
}

fn mailed_code(mailer: &EmulatorEmail) -> String {
    mailer
        .sent()
        .last()
        .unwrap()
        .text
        .lines()
        .find(|line| line.len() == 6 && line.bytes().all(|byte| byte.is_ascii_digit()))
        .expect("sign-in code in message")
        .to_owned()
}

async fn check_password_policy(enabled: bool, allowlist: Vec<String>, code: &str, message: &str) {
    let store = AuthStore::new_in_memory().with_signup_policy(enabled, allowlist);
    let router = app(store.clone());
    let response = post_json(
        &router,
        "/api/auth/sign-up/email",
        json!({ "email": EMAIL, "password": PASSWORD, "name": "Example" }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let body = body_json(response).await;
    assert_eq!(body["code"], code);
    assert_eq!(body["message"], message);
    assert!(
        store
            .users_by_email_matches(EMAIL)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn password_registration_closed() {
    check_password_policy(
        false,
        vec![],
        "REGISTRATION_CLOSED",
        "Registration is closed",
    )
    .await;
}

#[tokio::test]
async fn password_registration_allowlist() {
    check_password_policy(
        true,
        vec!["@allowed.example.test".into()],
        "EMAIL_NOT_ALLOWED",
        "Email is not allowed to register",
    )
    .await;
}

async fn check_code_policy(enabled: bool, allowlist: Vec<String>) {
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]);
    let otp = store.issue_otp(EMAIL, now_unix()).await.unwrap();
    let store = store.with_signup_policy(enabled, allowlist);
    let router = app(store.clone());
    let response = post_json(
        &router,
        "/api/auth/sign-in/email-otp",
        json!({ "email": EMAIL, "otp": otp, "name": "Example" }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let body = body_json(response).await;
    assert_eq!(body["code"], "INVALID_OTP");
    assert_eq!(body["message"], "Invalid OTP");
    assert!(
        store
            .users_by_email_matches(EMAIL)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn code_registration_closed() {
    check_code_policy(false, vec![]).await;
}

#[tokio::test]
async fn code_registration_allowlist() {
    check_code_policy(true, vec!["@allowed.example.test".into()]).await;
}

fn signup_cookie(response: &Response) -> String {
    let cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .find(|cookie| cookie.starts_with("__Host-rakazo.signup="))
        .expect("sign-up cookie");
    for attribute in [
        "Path=/",
        "HttpOnly",
        "SameSite=Lax",
        "Secure",
        "Max-Age=3600",
    ] {
        assert!(
            cookie.split("; ").any(|part| part == attribute),
            "{attribute}"
        );
    }
    cookie.split(';').next().unwrap().to_owned()
}

fn verification_path(mailer: &EmulatorEmail, index: usize) -> String {
    let messages = mailer.sent();
    let url = messages[index]
        .text
        .lines()
        .find_map(|line| Url::parse(line).ok())
        .expect("verification link in message");
    assert_eq!(url.path(), "/edge/api/auth/verify-email");
    format!(
        "/api/auth/verify-email?{}",
        url.query().expect("verification query")
    )
}

pub(super) async fn password_verification_flow(store: AuthStore, email: &str, allowlisted: bool) {
    let other_email = format!("other@{}", email.split_once('@').unwrap().1);
    let mailer = EmulatorEmail::new();
    let store = store
        .with_email_enabled(true)
        .with_secret(Some("test-signup-cookie-key".into()))
        .with_base_url(format!("{APP_ORIGIN}/edge"));
    let router = app_with_mailer(store.clone(), Arc::new(mailer.clone()));

    let first = post_json(&router, PASSWORD_SIGNUP, signup_body(email)).await;
    assert_eq!(first.status(), StatusCode::OK);
    let first_cookie = signup_cookie(&first);
    // Only an allowlisted server withholds the session until the address is verified.
    assert_eq!(first.headers().contains_key("set-auth-token"), !allowlisted);
    let first_body = body_json(first).await;
    assert_eq!(first_body["token"].is_null(), allowlisted);
    wait_for_auth_mail(&mailer, 1).await;

    let duplicate = post_json(&router, PASSWORD_SIGNUP, signup_body(email)).await;
    let duplicate_cookie = if allowlisted {
        assert_eq!(duplicate.status(), StatusCode::OK);
        assert!(!duplicate.headers().contains_key("set-auth-token"));
        let cookie = signup_cookie(&duplicate);
        assert_eq!(first_cookie.len(), cookie.len());
        let duplicate_body = body_json(duplicate).await;
        assert_eq!(first_body["user"]["email"], duplicate_body["user"]["email"]);
        assert_eq!(
            first_body["user"]["emailVerified"],
            duplicate_body["user"]["emailVerified"]
        );
        assert!(duplicate_body["token"].is_null());
        Some(cookie)
    } else {
        assert!(duplicate.status().is_client_error());
        assert!(!duplicate.headers().contains_key(header::SET_COOKIE));
        None
    };
    assert_eq!(mailer.sent().len(), 1);

    let (path, owner_cookie, existing_session) = if allowlisted {
        let refused = post_json(&router, PASSWORD_SIGNIN, signup_body(email)).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let cookie = signup_cookie(&refused);
        assert_eq!(body_json(refused).await["code"], "EMAIL_NOT_VERIFIED");
        wait_for_auth_mail(&mailer, 2).await;
        (verification_path(&mailer, 1), cookie, None)
    } else {
        let signed_in = post_json(&router, PASSWORD_SIGNIN, signup_body(email)).await;
        assert_eq!(signed_in.status(), StatusCode::OK);
        let session = body_json(signed_in).await["token"]
            .as_str()
            .unwrap()
            .to_owned();
        (verification_path(&mailer, 0), first_cookie, Some(session))
    };

    let other = post_json(&router, PASSWORD_SIGNUP, signup_body(&other_email)).await;
    assert_eq!(other.status(), StatusCode::OK);
    let other_cookie = signup_cookie(&other);
    let unknown = get_cookie(&router, "/api/auth/verify-email?token=unknown", None).await;
    assert_eq!(unknown.status(), StatusCode::FOUND);
    let fallback = unknown.headers()[header::LOCATION].clone();
    assert!(
        fallback
            .to_str()
            .unwrap()
            .contains("verification=email-code")
    );
    let user = store.users_by_email_matches(email).await.unwrap().remove(0);
    let session_value = store.sign_token(&format!("{}:{}", user.id, now_unix() + 7200));
    let session_value = format!("__Host-rakazo.signup={session_value}");
    let expired_cookie = store
        .signup_cookie(&user.id, now_unix() - 7200, true)
        .unwrap();
    let expired_cookie = expired_cookie.to_str().unwrap().split(';').next().unwrap();
    for cookie in [
        None,
        Some(other_cookie.as_str()),
        duplicate_cookie.as_deref(),
        Some(session_value.as_str()),
        Some(expired_cookie),
    ] {
        let elsewhere = get_cookie(&router, &path, cookie).await;
        assert_eq!(elsewhere.status(), StatusCode::FOUND);
        assert!(elsewhere.headers()[header::LOCATION] == fallback);
        assert!(!store.users_by_email_matches(email).await.unwrap()[0].email_verified);
    }

    if !allowlisted {
        policy::add_credentials(&store, &user, now_unix()).await;
    }
    let session_cookie = existing_session
        .as_ref()
        .map(|token| format!("better-auth.session_token={token}"));
    for cookie in [
        &owner_cookie,
        session_cookie.as_ref().unwrap_or(&owner_cookie),
    ] {
        let verified = get_cookie(&router, &path, Some(cookie)).await;
        assert_eq!(verified.status(), StatusCode::FOUND);
        assert!(verified.headers()[header::LOCATION] != fallback);
        assert!(!verified.headers().contains_key(header::SET_COOKIE));
    }
    let signin = post_json(&router, PASSWORD_SIGNIN, signup_body(email)).await;
    assert_eq!(signin.status(), StatusCode::OK);
    assert_eq!(body_json(signin).await["user"]["emailVerified"], true);
    if let Some(token) = existing_session {
        assert!(
            store
                .resolve_session_token(&token, now_unix())
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store.passkey_list_for_user(&user.id).await.unwrap().len(),
            1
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
            1
        );
    }

    let index = if allowlisted { 2 } else { 1 };
    wait_for_auth_mail(&mailer, index + 1).await;
    let elsewhere = get_cookie(&router, &verification_path(&mailer, index), None).await;
    assert_eq!(elsewhere.status(), StatusCode::FOUND);
    assert!(elsewhere.headers()[header::LOCATION] == fallback);
    let code = store.issue_otp(&other_email, now_unix()).await.unwrap();
    let signed_in = post_json(
        &router,
        OTP_SIGNIN,
        json!({ "email": other_email, "otp": code }),
    )
    .await;
    assert_eq!(signed_in.status(), StatusCode::OK);
    assert_eq!(body_json(signed_in).await["user"]["emailVerified"], true);
    let signin = post_json(&router, PASSWORD_SIGNIN, signup_body(&other_email)).await;
    assert_eq!(signin.status(), StatusCode::UNAUTHORIZED);
}

pub(super) async fn reset_redirects(store: AuthStore) {
    let mailer = EmulatorEmail::new();
    let store = store
        .with_base_url(APP_ORIGIN)
        .with_signup_policy(true, vec![]);
    store
        .sign_up(EMAIL, PASSWORD, None, now_unix())
        .await
        .unwrap();
    let queue = super::AuthMailQueue::new(Arc::new(mailer.clone()));
    let limits = crate::auth_rate_limit::AuthRateLimits::new(false, None, None).unwrap();
    let router = queue.build_router(|| {
        Router::new().nest("/api/auth", super::auth_router_with_limits(store, limits))
    });

    let reset = "/api/auth/request-password-reset";
    for redirect in [
        "//outside.example.test/reset",
        r"/\outside.example.test/reset",
        "/%2Foutside.example.test/reset",
        "/%255Coutside.example.test/reset",
        "https://outside.example.test/reset",
        "https://name@rakazo.example.test/reset",
        "https://%72akazo.example.test/reset",
        "other://reset",
    ] {
        for email in [EMAIL, "unknown@example.test"] {
            let denied = post_json(
                &router,
                reset,
                json!({ "email": email, "redirectTo": redirect }),
            )
            .await;
            assert_eq!(denied.status(), StatusCode::FORBIDDEN);
            let denied = body_json(denied).await;
            assert_eq!(denied["code"], "INVALID_REDIRECT_URL");
            assert_eq!(denied["message"], "Invalid redirectURL");
        }
    }
    assert_eq!(mailer.sent_count(), 0);

    for (redirect, expected_path, scheme) in [
        (None, "/reset-password", None),
        (Some(""), "/reset-password", None),
        (Some("/finish"), "/finish", None),
        (
            Some("https://rakazo.example.test/finish?state=ok#confirm"),
            "/finish",
            Some("https"),
        ),
        (Some("rakazo://account/finish"), "/finish", Some("rakazo")),
        (
            Some("rakazo-exact://account/finish"),
            "/finish",
            Some("rakazo-exact"),
        ),
    ] {
        let mut body = json!({ "email": EMAIL });
        if let Some(redirect) = redirect {
            body["redirectTo"] = json!(redirect);
        }
        let sent_before = mailer.sent_count();
        let known = post_json(&router, reset, body.clone()).await;
        body["email"] = json!("unknown@example.test");
        let unknown = post_json(&router, reset, body).await;
        assert_eq!(known.status(), StatusCode::OK);
        assert_eq!(unknown.status(), StatusCode::OK);
        assert_eq!(body_json(known).await, body_json(unknown).await);
        wait_for_auth_mail(&mailer, sent_before + 1).await;
        let messages = mailer.sent();
        let link = messages[sent_before]
            .text
            .lines()
            .find_map(|line| Url::parse(line).ok())
            .expect("absolute reset link");
        assert_eq!(link.path(), expected_path);
        if let Some(scheme) = scheme {
            assert_eq!(link.scheme(), scheme);
        } else {
            assert!(matches!(link.scheme(), "http" | "https"));
            assert!(link.has_host());
        }
        assert!(
            link.query_pairs()
                .any(|(name, value)| name == "token" && !value.is_empty())
        );
        if scheme == Some("https") {
            assert!(
                link.query_pairs()
                    .any(|(name, value)| name == "state" && value == "ok")
            );
            assert_eq!(link.fragment(), Some("confirm"));
        }
    }
    queue.drain().await;
    assert_eq!(mailer.sent_count(), 6);
}

#[tokio::test]
async fn reset_redirects_in_memory() {
    reset_redirects(AuthStore::new_in_memory()).await;
}

#[tokio::test]
async fn password_registration_mailbox_verification() {
    for allowlist in [vec![], vec![" @EXAMPLE.TEST ".into()]] {
        let allowlisted = !allowlist.is_empty();
        let store = AuthStore::new_in_memory().with_signup_policy(true, allowlist);
        password_verification_flow(store, EMAIL, allowlisted).await;
    }
}

#[tokio::test]
async fn password_registration_requires_delivery_with_allowlist() {
    let store = AuthStore::new_in_memory()
        .with_signup_policy(true, vec![EMAIL.into()])
        .with_email_enabled(false);
    let router = app(store.clone());
    let response = post_json(&router, PASSWORD_SIGNUP, signup_body(EMAIL)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    assert_eq!(
        body_json(response).await["message"],
        "Registration requires email delivery"
    );
    assert!(
        store
            .users_by_email_matches(EMAIL)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn password_registration_and_existing_signin() {
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]);
    let router = app(store.clone());
    let signup = post_json(&router, PASSWORD_SIGNUP, signup_body(EMAIL)).await;
    assert_eq!(signup.status(), StatusCode::OK);
    assert!(signup.headers().contains_key(header::SET_COOKIE));
    let store = store.with_signup_policy(false, vec![]);
    let router = app(store.clone());
    let known = post_json(&router, PASSWORD_SIGNUP, signup_body(EMAIL)).await;
    let unknown = post_json(
        &router,
        PASSWORD_SIGNUP,
        signup_body("unknown@example.test"),
    )
    .await;
    assert_eq!(known.status(), StatusCode::BAD_REQUEST);
    assert_eq!(known.status(), unknown.status());
    assert_eq!(body_json(known).await, body_json(unknown).await);
    assert_eq!(
        post_json(&router, PASSWORD_SIGNIN, signup_body(EMAIL))
            .await
            .status(),
        StatusCode::OK
    );
}

async fn otp_signin_flow(store: AuthStore, email: &str) {
    let mailer = EmulatorEmail::new();
    let router = app_with_mailer(store, Arc::new(mailer.clone()));
    let issued = post_json(&router, OTP_ISSUE, otp_request(email)).await;
    assert_eq!(issued.status(), StatusCode::OK);
    assert_eq!(body_json(issued).await, json!({ "success": true }));
    wait_for_auth_mail(&mailer, 1).await;
    assert_eq!(mailer.sent().len(), 1);
    let otp = mailed_code(&mailer);
    let response = post_json(&router, OTP_SIGNIN, json!({ "email": email, "otp": otp })).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key(header::SET_COOKIE));
    let replay = post_json(&router, OTP_SIGNIN, json!({ "email": email, "otp": otp })).await;
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(replay).await["code"], "INVALID_OTP");
}

#[tokio::test]
async fn code_registration_and_existing_signin() {
    for allowlist in [vec![], vec![EMAIL.to_uppercase()]] {
        let store = AuthStore::new_in_memory().with_signup_policy(true, allowlist);
        otp_signin_flow(store.clone(), EMAIL).await;
        assert!(store.users_by_email_matches(EMAIL).await.unwrap()[0].email_verified);
        otp_signin_flow(
            store.with_signup_policy(false, vec!["@other.test".into()]),
            EMAIL,
        )
        .await;
    }
}

#[tokio::test]
async fn code_request_response_is_generic() {
    for (enabled, allowlist) in [(false, vec![]), (true, vec!["@other.test".into()])] {
        let mailer = EmulatorEmail::new();
        let store = AuthStore::new_in_memory().with_signup_policy(enabled, allowlist);
        let router = app_with_mailer(store.clone(), Arc::new(mailer.clone()));
        let refused = post_json(&router, OTP_ISSUE, otp_request(EMAIL)).await;
        assert_eq!(refused.status(), StatusCode::OK);
        assert_eq!(body_json(refused).await, json!({ "success": true }));
        assert!(mailer.sent().is_empty());
        assert!(store.lock().otps.is_empty());
    }
}

#[test]
fn registration_configuration_validation() {
    let enabled = |value: &str| {
        SignupPolicy::read(|name| {
            if name == "SIGNUPS_ENABLED" {
                Ok(value.to_owned())
            } else {
                Err(VarError::NotPresent)
            }
        })
    };
    for value in ["", "  ", "  True \t", "1"] {
        assert!(enabled(value).unwrap().enabled_for(None));
    }
    for value in [" false ", "0"] {
        assert!(!enabled(value).unwrap().enabled_for(None));
    }
    for value in ["flase", "yes", "2"] {
        assert_eq!(
            enabled(value).err(),
            Some("SIGNUPS_ENABLED must be true or false")
        );
    }

    let validate_oidc = |issuer: Option<&str>, credentials: bool| {
        SignupPolicy::validate_startup(|name| match name {
            "AUTH_PASSWORD_ENABLED" => Ok("false".into()),
            "OIDC_ISSUER" => issuer.map(str::to_owned).ok_or(VarError::NotPresent),
            "OIDC_CLIENT_ID" | "OIDC_CLIENT_SECRET" if credentials => Ok("fixture".into()),
            _ => Err(VarError::NotPresent),
        })
    };
    for (issuer, credentials) in [(None, false), (Some(OIDC_ISSUER), false), (None, true)] {
        assert_eq!(
            validate_oidc(issuer, credentials),
            Err("AUTH_PASSWORD_ENABLED=false requires OIDC configuration")
        );
    }
    assert!(validate_oidc(Some(OIDC_ISSUER), true).is_ok());
    assert_eq!(
        validate_oidc(Some("http://oidc.example.test"), true),
        Err("OIDC_ISSUER must be an HTTPS issuer URL")
    );
    assert_eq!(
        SignupPolicy::read(|key| match key {
            "AUTH_PASSWORD_ENABLED" => Ok("flase".into()),
            _ => Err(VarError::NotPresent),
        })
        .err(),
        Some("AUTH_PASSWORD_ENABLED must be true or false")
    );
    assert!(
        SignupPolicy::validate_startup(|key| match key {
            "RAKAZO_FIRST_ACCOUNT_SETUP" => Ok("true".into()),
            _ => Err(VarError::NotPresent),
        })
        .is_ok()
    );

    #[cfg(unix)]
    for name in [
        "SIGNUPS_ENABLED",
        "SIGNUP_ALLOWLIST",
        "RAKAZO_DESKTOP_STACK_TOKEN",
    ] {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        assert!(
            SignupPolicy::read(|key| {
                if key == name {
                    Err(VarError::NotUnicode(OsString::from_vec(vec![0xff])))
                } else {
                    Err(VarError::NotPresent)
                }
            })
            .is_err()
        );
    }
}

#[tokio::test]
async fn desktop_registration_requires_local_cookie() {
    const DESKTOP_TOKEN: &str = "desktop-test-key";
    let mut store = AuthStore::new_in_memory();
    store.signup_policy = SignupPolicy::read(|key| {
        if key == "RAKAZO_DESKTOP_STACK_TOKEN" {
            Ok(DESKTOP_TOKEN.into())
        } else {
            Err(VarError::NotPresent)
        }
    })
    .unwrap();
    let router = app(store.clone());
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, DESKTOP_TOKEN.as_bytes());
    let digest = ring::hmac::sign(&key, b"rakazo:local-signup");
    let cookie_digest = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let cookie = format!("rakazo_local_signup={cookie_digest}");
    let missing = post_json(&router, PASSWORD_SIGNUP, signup_body(EMAIL)).await;
    let invalid = post_json_cookie(
        &router,
        PASSWORD_SIGNUP,
        signup_body(EMAIL),
        "rakazo_local_signup=invalid",
    )
    .await;
    for response in [missing, invalid] {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(response).await["code"], "REGISTRATION_CLOSED");
    }
    let valid = post_json_cookie(&router, PASSWORD_SIGNUP, signup_body(EMAIL), &cookie).await;
    assert_eq!(valid.status(), StatusCode::OK);
    assert_eq!(store.users_by_email_matches(EMAIL).await.unwrap().len(), 1);
    let anonymous = get_cookie(&router, "/api/auth/capabilities", None).await;
    assert_eq!(body_json(anonymous).await["registrationOpen"], false);
    let desktop = get_cookie(&router, "/api/auth/capabilities", Some(&cookie)).await;
    assert_eq!(body_json(desktop).await["registrationOpen"], true);
}

#[derive(Default)]
struct FixtureProvider(Mutex<Value>);

#[async_trait::async_trait]
impl SocialGateway for FixtureProvider {
    async fn exchange_code(
        &self,
        _: &ResolvedProvider,
        _: &str,
        _: &str,
        _: &str,
        _: i64,
    ) -> Result<OAuthTokens, String> {
        Ok(OAuthTokens {
            id_token: Some(mint_fake_id_token(&self.0.lock().unwrap())),
            ..Default::default()
        })
    }

    async fn fetch_jwks(&self, _: &ResolvedProvider) -> Result<Vec<Value>, String> {
        Ok(vec![
            json!({"kty": "RSA", "kid": "test-key-1", "use": "sig", "alg": "RS256", "n": TEST_JWKS_N, "e": "AQAB"}),
        ])
    }

    async fn fetch_discovery(&self, issuer: &str) -> Result<Value, String> {
        Ok(
            json!({ "issuer": issuer, "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"), "jwks_uri": format!("{issuer}/jwks") }),
        )
    }
}

const OIDC_ISSUER: &str = "https://oidc.example.test";
const SOCIAL_CLIENT: &str = "fixture-client";

fn with_social(
    store: AuthStore,
    gateway: Arc<FixtureProvider>,
    allow_signup_bypass: bool,
) -> AuthStore {
    store
        .with_base_url(APP_ORIGIN)
        .with_social_config(Some(SocialAuthConfig {
            providers: vec![
                BuiltinSocialProvider::Google(GoogleProviderConfig {
                    client_id: SOCIAL_CLIENT.into(),
                    client_secret: "fixture-client-secret".into(),
                }),
                BuiltinSocialProvider::Apple(AppleProviderConfig {
                    client_id: SOCIAL_CLIENT.into(),
                    team_id: "test-team".into(),
                    key_id: "test-key".into(),
                    private_key: String::new(),
                }),
            ],
        }))
        .with_oidc_config(Some(OidcConfig {
            issuer: OIDC_ISSUER.into(),
            client_id: SOCIAL_CLIENT.into(),
            client_secret: "fixture-client-secret".into(),
            name: "Fixture provider".into(),
            scopes: vec!["openid".into(), "email".into()],
            allow_signup_bypass,
            email_verified_claim: None,
        }))
        .with_gateway(gateway)
}

async fn social_callback(
    router: &Router,
    gateway: &FixtureProvider,
    provider: &str,
    subject: &str,
    email: &str,
    verified: bool,
) -> Response {
    let init = post_json(router, "/api/auth/sign-in/social", json!({
        "provider": provider, "disableRedirect": true, "callbackURL": format!("{APP_ORIGIN}/app"),
        "errorCallbackURL": format!("{APP_ORIGIN}/sign-in"),
    })).await;
    assert_eq!(init.status(), StatusCode::OK);
    let cookie = init
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let authorize = Url::parse(body_json(init).await["url"].as_str().unwrap()).unwrap();
    let param = |name: &str| {
        authorize
            .query_pairs()
            .find(|(key, _)| key == name)
            .unwrap()
            .1
            .into_owned()
    };
    let issuer = match provider {
        "google" => "https://accounts.google.com",
        "apple" => "https://appleid.apple.com",
        "oidc" => OIDC_ISSUER,
        _ => unreachable!("fixture provider"),
    };
    let now = now_unix();
    *gateway.0.lock().unwrap() = json!({"iss": issuer, "aud": SOCIAL_CLIENT, "sub": subject,
        "email": email, "email_verified": verified, "name": "Example", "nonce": param("nonce"),
        "iat": now, "exp": now + 300 });
    let callback = format!(
        "/api/auth/callback/{provider}?code=fixture&state={}",
        param("state")
    );
    get_cookie(router, &callback, Some(&cookie)).await
}

fn assert_social_result(response: &Response, expected_error: Option<&str>) {
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    let target = Url::parse(location).unwrap();
    let error = target
        .query_pairs()
        .find(|(name, _)| name == "error")
        .map(|(_, value)| value);
    assert_eq!(error.as_deref(), expected_error);
    assert_eq!(
        target.path(),
        if expected_error.is_some() {
            "/sign-in"
        } else {
            "/app"
        }
    );
    assert_eq!(
        response.headers().contains_key("set-auth-token"),
        expected_error.is_none()
    );
}

#[tokio::test]
async fn builtin_social_registration_policy() {
    for (provider, email) in [
        ("google", "registration@gmail.com"),
        ("apple", "registration@icloud.com"),
    ] {
        for (enabled, allowlist, verified, expected) in [
            (true, vec![], true, None),
            (false, vec![], true, Some("REGISTRATION_CLOSED")),
            (true, vec![email.to_owned()], true, None),
            (
                true,
                vec!["@other.test".into()],
                true,
                Some("EMAIL_NOT_ALLOWED"),
            ),
            (true, vec![], false, Some("EMAIL_VERIFICATION_REQUIRED")),
        ] {
            let gateway = Arc::new(FixtureProvider::default());
            let store = with_social(AuthStore::new_in_memory(), gateway.clone(), false)
                .with_signup_policy(enabled, allowlist);
            let response = social_callback(
                &app(store.clone()),
                &gateway,
                provider,
                "subject",
                email,
                verified,
            )
            .await;
            assert_social_result(&response, expected);
            assert_eq!(
                store.users_by_email_matches(email).await.unwrap().len(),
                usize::from(expected.is_none())
            );
            if expected.is_none() {
                let closed = app(store.with_signup_policy(false, vec![]));
                let existing =
                    social_callback(&closed, &gateway, provider, "subject", email, verified).await;
                assert_social_result(&existing, None);
            }
        }
    }
}

#[tokio::test]
async fn oidc_registration_policy() {
    for (enabled, allowlist, bypass, verified, expected) in [
        (true, vec![], false, false, None),
        (false, vec![], false, true, Some("REGISTRATION_CLOSED")),
        (true, vec![EMAIL.into()], false, true, None),
        (
            true,
            vec![EMAIL.into()],
            false,
            false,
            Some("EMAIL_VERIFICATION_REQUIRED"),
        ),
        (
            true,
            vec!["@other.test".into()],
            false,
            true,
            Some("EMAIL_NOT_ALLOWED"),
        ),
        (true, vec!["@other.test".into()], true, false, None),
        (
            false,
            vec!["@other.test".into()],
            true,
            true,
            Some("REGISTRATION_CLOSED"),
        ),
    ] {
        let gateway = Arc::new(FixtureProvider::default());
        let store = with_social(AuthStore::new_in_memory(), gateway.clone(), bypass)
            .with_signup_policy(enabled, allowlist);
        let response = social_callback(
            &app(store.clone()),
            &gateway,
            "oidc",
            "subject",
            EMAIL,
            verified,
        )
        .await;
        assert_social_result(&response, expected);
        assert_eq!(
            store.users_by_email_matches(EMAIL).await.unwrap().len(),
            usize::from(expected.is_none())
        );
    }
}

async fn directory_post(router: &Router, email: &str, token: &str, active: bool) -> Response {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/scim/v2/Users")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/scim+json")
                .body(Body::from(
                    json!({ "userName": email, "externalId": email, "active": active }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn directory_provisioning_policy() {
    for (enabled, allowlist) in [
        (true, vec![]),
        (false, vec![]),
        (true, vec![EMAIL.into()]),
        (true, vec!["@other.test".into()]),
    ] {
        let store = AuthStore::new_in_memory()
            .with_signup_policy(enabled, allowlist)
            .with_scim_token(Some(SCIM_TOKEN.into()));
        let router = app(store.clone());
        assert_eq!(
            directory_post(&router, EMAIL, "invalid", true)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(
            store
                .users_by_email_matches(EMAIL)
                .await
                .unwrap()
                .is_empty()
        );
        let created = directory_post(&router, EMAIL, SCIM_TOKEN, true).await;
        assert_eq!(created.status(), StatusCode::CREATED);
        assert!(!created.headers().contains_key(header::SET_COOKIE));
        assert_eq!(store.users_by_email_matches(EMAIL).await.unwrap().len(), 1);
        assert!(store.lock().sessions_by_hash.is_empty());
    }
}

#[path = "auth_registration_pg_tests.rs"]
mod pg;

#[path = "auth_registration_policy_tests.rs"]
mod policy;

async fn directory_provisioned_account_can_sign_in(store: AuthStore) {
    let gateway = Arc::new(FixtureProvider::default());
    let store = with_social(store, gateway.clone(), false)
        .with_signup_policy(false, vec!["listed@example.test".into()])
        .with_scim_token(Some(SCIM_TOKEN.into()));
    let router = app(store.clone());
    assert_eq!(
        directory_post(&router, EMAIL, SCIM_TOKEN, true)
            .await
            .status(),
        StatusCode::CREATED,
    );

    let unverified = social_callback(&router, &gateway, "oidc", "subject", EMAIL, false).await;
    assert_social_result(&unverified, Some("account_not_linked"));

    let verified = social_callback(&router, &gateway, "oidc", "subject", EMAIL, true).await;
    assert_social_result(&verified, None);
    let users = store.users_by_email_matches(EMAIL).await.unwrap();
    assert_eq!(users.len(), 1);
    assert!(users[0].email_verified);
}

#[tokio::test]
async fn directory_provisioned_account_can_sign_in_when_closed() {
    directory_provisioned_account_can_sign_in(AuthStore::new_in_memory()).await;
}

#[tokio::test]
async fn code_request_does_not_wait_for_delivery() {
    use rakazo_adapters::{EmailError, EmailProvider, EmailProviderDescriptor, TransactionalEmail};
    use std::{
        future::{Future, pending},
        pin::Pin,
        time::Duration,
    };

    struct PausedMail;
    impl EmailProvider for PausedMail {
        fn describe(&self) -> EmailProviderDescriptor {
            EmulatorEmail::new().describe()
        }

        fn send<'a>(
            &'a self,
            _message: TransactionalEmail,
        ) -> Pin<Box<dyn Future<Output = Result<(), EmailError>> + Send + 'a>> {
            Box::pin(pending())
        }
    }

    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]);
    let router = app_with_mailer(store.clone(), Arc::new(PausedMail));
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        post_json(&router, OTP_ISSUE, otp_request(EMAIL)),
    )
    .await
    .expect("code request answered while delivery was pending");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await, json!({ "success": true }));
    assert!(store.lock().otps.contains_key(EMAIL));
}

#[path = "auth_registration_cookie_tests.rs"]
mod cookies;
