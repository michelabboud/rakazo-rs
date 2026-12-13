use super::*;

pub(super) async fn repeat_password_signup_keeps_browser_proof(store: AuthStore) {
    let mailer = EmulatorEmail::new();
    let store = store
        .with_signup_policy(true, vec!["@example.test".into()])
        .with_email_enabled(true)
        .with_base_url(format!("{APP_ORIGIN}/edge"));
    let router = app_with_mailer(store.clone(), Arc::new(mailer.clone()));
    let first = post_json(&router, PASSWORD_SIGNUP, signup_body(EMAIL)).await;
    assert_eq!(first.status(), StatusCode::OK);
    let first_cookie = signup_cookie(&first);
    wait_for_auth_mail(&mailer, 1).await;

    let other = post_json(&router, PASSWORD_SIGNUP, signup_body("other@example.test")).await;
    assert_eq!(other.status(), StatusCode::OK);
    let other_cookie = signup_cookie(&other);
    wait_for_auth_mail(&mailer, 2).await;
    let path = verification_path(&mailer, 0);
    let unrelated = post_json_cookie(&router, PASSWORD_SIGNUP, signup_body(EMAIL), &other_cookie)
        .await;
    assert_eq!(unrelated.status(), StatusCode::OK);
    let unrelated_cookie = signup_cookie(&unrelated);
    let refused = get_cookie(&router, &path, Some(&unrelated_cookie)).await;
    assert_eq!(refused.status(), StatusCode::FOUND);
    assert!(!store.users_by_email_matches(EMAIL).await.unwrap()[0].email_verified);

    let repeated = post_json_cookie(&router, PASSWORD_SIGNUP, signup_body(EMAIL), &first_cookie)
        .await;
    assert_eq!(repeated.status(), StatusCode::OK);
    let renewed_cookie = signup_cookie(&repeated);
    assert!(body_json(repeated).await["token"].is_null());
    assert_eq!(mailer.sent().len(), 2);

    let response = get_cookie(&router, &path, Some(&renewed_cookie)).await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(store.users_by_email_matches(EMAIL).await.unwrap()[0].email_verified);
}

#[tokio::test]
async fn repeat_password_signup_keeps_browser_proof_in_memory() {
    repeat_password_signup_keeps_browser_proof(AuthStore::new_in_memory()).await;
}

pub(super) async fn signup_cookie_matches_base_scheme(store: AuthStore, https: bool) {
    const PLAIN: &str = "rakazo.signup";
    const SECURE: &str = "__Host-rakazo.signup";
    let (origin, name, other_name) = if https {
        (APP_ORIGIN, SECURE, PLAIN)
    } else {
        ("http://rakazo.example.test", PLAIN, SECURE)
    };
    let mailer = EmulatorEmail::new();
    let store = store
        .with_signup_policy(true, vec![EMAIL.into()])
        .with_email_enabled(true)
        .with_base_url(format!("{origin}/edge"));
    let router = app_with_mailer(store.clone(), Arc::new(mailer.clone()));
    let first = post_json(&router, PASSWORD_SIGNUP, signup_body(EMAIL)).await;
    assert_eq!(first.status(), StatusCode::OK);
    let header = first.headers()[header::SET_COOKIE].to_str().unwrap();
    let mut parts = header.split("; ");
    let cookie = parts.next().unwrap();
    let (actual_name, value) = cookie.split_once('=').unwrap();
    assert_eq!(actual_name, name);
    let attributes: Vec<_> = parts.collect();
    for attribute in ["Path=/", "HttpOnly", "SameSite=Lax", "Max-Age=3600"] {
        assert!(attributes.contains(&attribute), "{attribute}");
    }
    assert_eq!(attributes.contains(&"Secure"), https);
    assert!(!attributes.iter().any(|part| {
        part.split_once('=').is_some_and(|(name, _)| name.eq_ignore_ascii_case("Domain"))
    }));
    wait_for_auth_mail(&mailer, 1).await;

    let path = verification_path(&mailer, 0);
    let wrong_cookie = format!("{other_name}={value}");
    let refused = get_cookie(&router, &path, Some(&wrong_cookie)).await;
    assert_eq!(refused.status(), StatusCode::FOUND);
    assert!(!store.users_by_email_matches(EMAIL).await.unwrap()[0].email_verified);
    let accepted = get_cookie(&router, &path, Some(cookie)).await;
    assert_eq!(accepted.status(), StatusCode::FOUND);
    assert!(store.users_by_email_matches(EMAIL).await.unwrap()[0].email_verified);
}

#[tokio::test]
async fn signup_cookie_matches_base_scheme_in_memory() {
    for https in [false, true] {
        signup_cookie_matches_base_scheme(AuthStore::new_in_memory(), https).await;
    }
}
