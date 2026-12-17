use axum::{
    Router,
    extract::{Request, State},
    http::Method,
    middleware::{Next, from_fn_with_state},
    response::Response,
    routing::{MethodFilter, MethodRouter},
};

use super::*;
use crate::auth_rate_limit::check_auth_request_limit;

fn mounted_routes(mut note: impl FnMut(&'static str, Method)) -> [Router<AuthState>; 3] {
    macro_rules! routes {
        ($($path:literal => $($method:ident $handler:path),+);+ $(;)?) => {
            Router::new()$(.route($path, MethodRouter::new()$(.on({
                note($path, Method::$method);
                MethodFilter::$method
            }, $handler))+))+
        };
    }

    let password = routes! {
        "/sign-up/email" => POST password_registration::sign_up;
        "/sign-in/email" => POST password_registration::sign_in;
        "/email-otp/send-verification-otp" => POST send_verification_otp;
        "/sign-in/email-otp" => POST sign_in_email_otp;
        "/request-password-reset" => POST request_password_reset;
        "/reset-password" => POST reset_password;
    };
    let passkey = routes! {
        "/sign-in/passkey" => POST verify_authentication;
        "/passkey/generate-register-options" => GET generate_registration_options, POST generate_registration_options;
        "/passkey/generate-registration-options" => GET generate_registration_options, POST generate_registration_options;
        "/passkey/generate-authenticate-options" => GET generate_authentication_options, POST generate_authentication_options;
        "/passkey/verify-registration" => POST verify_registration;
        "/passkey/verify-authentication" => POST verify_authentication;
        "/passkey/list-user-passkeys" => GET list_passkeys;
        "/passkey/delete-passkey" => POST delete_passkey;
        "/passkey/update-passkey" => POST update_passkey;
        "/mobile-passkey/start" => POST start_mobile_passkey;
        "/mobile-passkey/exchange" => POST exchange_mobile_passkey;
        "/mobile-passkey" => GET mobile_passkey_page;
        "/mobile-passkey.css" => GET mobile_passkey_css;
        "/mobile-passkey.js" => GET mobile_passkey_js;
    };
    let other = routes! {
        "/verify-email" => GET password_registration::verify_email;
        "/sign-out" => POST sign_out;
        "/get-session" => GET get_session;
        "/sign-in/social" => POST sign_in_social;
        "/link-social" => POST link_social;
        "/account-security" => GET account_security;
        "/confirm-identity" => POST confirm_identity;
        "/request-identity-code" => POST request_identity_code;
        "/request-account-deletion" => POST account_deletion_handlers::request_account_deletion;
        "/delete-user" => POST account_deletion_handlers::delete_user;
        "/delete-user/callback" => GET account_deletion_handlers::delete_user_callback;
        "/callback/{id}" => GET oauth_callback, POST oauth_callback_post;
        "/expo-authorization-proxy" => GET expo_authorization_proxy;
        "/capabilities" => GET auth_capabilities;
        "/scim/v2/{*rest}" => GET scim_handler, POST scim_handler, PUT scim_handler,
            PATCH scim_handler, DELETE scim_handler;
        "/{*rest}" => GET auth_fallthrough, POST auth_fallthrough;
    };
    [password, passkey, other]
}

async fn password_auth_route(
    State(policy): State<SignupPolicy>,
    request: Request,
    next: Next,
) -> AuthResult<Response> {
    policy.require_password_auth()?;
    Ok(next.run(request).await)
}

async fn passkey_auth_route(
    State(policy): State<SignupPolicy>,
    request: Request,
    next: Next,
) -> AuthResult<Response> {
    policy.require_passkey_auth()?;
    Ok(next.run(request).await)
}

pub(super) fn auth_router_with_queue(
    store: AuthStore,
    mail: AuthMailQueue,
    limits: AuthRateLimits,
    account_deletion: Option<Arc<dyn DeletesAccount>>,
) -> Router {
    let redirects = AuthRedirects::from_process(&store.base_url());
    let [password, passkey, other] = mounted_routes(|_, _| {});
    let password = password.route_layer(from_fn_with_state(store.signup_policy.clone(), password_auth_route));
    let passkey = passkey.route_layer(from_fn_with_state(store.signup_policy.clone(), passkey_auth_route));
    let state = AuthState { store, mail, redirects, limits, account_deletion };
    password.merge(passkey).merge(other)
        .route_layer(from_fn_with_state(state.clone(), check_auth_request_limit))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_rate_limit::route_rule;

    const EXEMPTIONS: &[(Method, &str, &str)] = &[
        (Method::GET, "/verify-email", "Requires an issued token and browser proof."),
        (Method::GET, "/passkey/generate-register-options", "Requires the owner's session."),
        (Method::POST, "/passkey/generate-register-options", "Requires the owner's session."),
        (Method::GET, "/passkey/generate-registration-options", "Requires the owner's session."),
        (Method::POST, "/passkey/generate-registration-options", "Requires the owner's session."),
        (Method::POST, "/passkey/delete-passkey", "Requires the owner's session."),
        (Method::POST, "/passkey/update-passkey", "Requires the owner's session."),
        (Method::POST, "/sign-out", "Revokes only the presented session."),
        (Method::POST, "/sign-in/social", "Keeps provider sign-in open independently of credential limits."),
        (Method::POST, "/link-social", "Requires a signed-in account and a verified provider identity."),
        (Method::GET, "/callback/{id}", "Requires single-use OAuth state and provider verification."),
        (Method::POST, "/callback/{id}", "Requires single-use OAuth state and provider verification."),
        (Method::POST, "/scim/v2/{*rest}", "Requires the configured directory bearer token."),
        (Method::PUT, "/scim/v2/{*rest}", "Requires the configured directory bearer token."),
        (Method::PATCH, "/scim/v2/{*rest}", "Requires the configured directory bearer token."),
        (Method::DELETE, "/scim/v2/{*rest}", "Requires the configured directory bearer token."),
        (Method::POST, "/{*rest}", "Returns a route error without handling a credential."),
    ];

    #[test]
    fn mounted_auth_mutations_are_limited_or_have_an_exemption() {
        let mut seen = std::collections::HashSet::new();
        let _ = mounted_routes(|path, method| {
            let exempt = EXEMPTIONS.iter().find(|(m, p, _)| *m == method && *p == path);
            let limited = route_rule(&method, path).is_some();
            let changes_state = !method.is_safe() || matches!(
                path,
                "/verify-email" | "/callback/{id}" | "/passkey/generate-authenticate-options"
                    | "/passkey/generate-register-options" | "/passkey/generate-registration-options"
            );
            if changes_state {
                assert!(limited || exempt.is_some(), "{method} {path} needs a limit or an exemption");
            }
            if let Some((_, _, reason)) = exempt {
                assert!(!reason.is_empty() && !limited, "stale exemption for {method} {path}");
                assert!(seen.insert((method, path)), "duplicate route exemption");
            }
        });
        assert_eq!(seen.len(), EXEMPTIONS.len(), "an exemption must name a mounted route");
    }
}
