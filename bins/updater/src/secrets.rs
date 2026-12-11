//! TS source: ~/projects/rakazo/packages/core/src/node/secrets-guard.ts
//! (`resolveUpdaterToken`, `hasValidBearerToken`, `timingSafeStringEqual`,
//! `resolveDedicatedSecret`, `isDevSecretAllowed`).
//!
//! The updater sidecar holds the Docker socket, which is root-equivalent on
//! the host, so its bearer credential must be dedicated: it may not reuse the
//! cookie-signing or sandbox credentials, may not be missing, and outside
//! local development it must be at least 32 characters and not a known
//! placeholder.

use std::collections::BTreeMap;

pub const UPDATER_TOKEN_ENV: &str = "RAKAZO_UPDATER_TOKEN";

const DEDICATED_SECRET_PLACEHOLDERS: &[&str] = &[
    "dev-supervisor-token-change-me-32chars",
    "dev-screen-proxy-secret-change-me-32chars",
    "test-only-meeting-signing-key-change-before-production",
    "replace-with-32-plus-character-supervisor-token",
    "replace-with-32-plus-character-screen-proxy-secret",
];

/// Whether dev placeholder/short secrets are tolerated in this environment.
pub fn is_dev_secret_allowed(env: &BTreeMap<String, String>) -> bool {
    if env.get("RAKAZO_ALLOW_DEV_SECRETS").map(String::as_str) == Some("1") {
        return true;
    }
    if matches!(env.get("VITEST").map(String::as_str), Some("true" | "1")) {
        return true;
    }
    matches!(
        env.get("NODE_ENV").map(String::as_str),
        Some("development" | "test")
    )
}

/// Resolves `RAKAZO_UPDATER_TOKEN` with the same rules as
/// `resolveDedicatedSecret` in the TS source: no development fallback exists
/// for this credential, so a missing value always fails.
pub fn resolve_updater_token(env: &BTreeMap<String, String>) -> Result<String, String> {
    let conflicts = [
        "BETTER_AUTH_SECRET",
        "SANDBOX_SUPERVISOR_TOKEN",
        "SCREEN_PROXY_SECRET",
    ];
    let value = env
        .get(UPDATER_TOKEN_ENV)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    if value.is_empty() {
        return Err(
            "Set RAKAZO_UPDATER_TOKEN to a dedicated random updater credential.".to_string(),
        );
    }
    let dev_allowed = is_dev_secret_allowed(env);
    if !dev_allowed && DEDICATED_SECRET_PLACEHOLDERS.contains(&value.as_str()) {
        return Err(format!(
            "Replace the {UPDATER_TOKEN_ENV} placeholder with a dedicated random credential."
        ));
    }
    // The TS comparison is trimmed candidate vs the raw sibling values.
    if conflicts.iter().any(|name| env.get(*name) == Some(&value)) {
        return Err(
            "RAKAZO_UPDATER_TOKEN must differ from BETTER_AUTH_SECRET, SANDBOX_SUPERVISOR_TOKEN, and SCREEN_PROXY_SECRET."
                .to_string(),
        );
    }
    if !dev_allowed && value.chars().count() < 32 {
        return Err(format!(
            "{UPDATER_TOKEN_ENV} must be at least 32 characters outside local tests."
        ));
    }
    Ok(value)
}

/// Constant-time equality: inspects every byte regardless of where the first
/// difference falls. Length is compared first, as in the TS source.
pub fn timing_safe_string_equal(supplied: Option<&str>, expected: &str) -> bool {
    let candidate = supplied.unwrap_or("");
    let actual = expected.as_bytes();
    let candidate = candidate.as_bytes();
    if actual.len() != candidate.len() {
        return false;
    }
    let mut difference: u8 = 0;
    for index in 0..actual.len() {
        difference |= actual[index] ^ candidate[index];
    }
    difference == 0
}

/// Validates an `Authorization` header carrying `Bearer <token>`. The scheme
/// match is case-insensitive on the first seven characters (`bearer ` with a
/// plain space), exactly as the TS source slices it.
pub fn has_valid_bearer_token(authorization: Option<&str>, expected_token: &str) -> bool {
    let supplied = authorization.and_then(|header| {
        let mut chars = header.chars();
        let prefix: String = chars.by_ref().take(7).collect();
        if prefix.to_lowercase() == "bearer " {
            Some(chars.as_str())
        } else {
            None
        }
    });
    timing_safe_string_equal(supplied, expected_token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn bearer_token_accepts_only_the_exact_scheme_and_token() {
        let token = "secret-token";
        for (header, expected) in [
            (Some("Bearer secret-token"), true),
            (Some("bearer secret-token"), true),
            (Some("BEARER secret-token"), true),
            (Some("Bearer wrong-token!!"), false),
            (Some("Bearersecret-token"), false),
            (Some("Bearer\tsecret-token"), false),
            (Some("secret-token"), false),
            (Some("Basic secret-token"), false),
            (None, false),
        ] {
            assert_eq!(
                has_valid_bearer_token(header, token),
                expected,
                "{header:?}"
            );
        }
    }

    #[test]
    fn timing_safe_equality_covers_length_and_content() {
        assert!(timing_safe_string_equal(Some("abc"), "abc"));
        assert!(!timing_safe_string_equal(Some("abd"), "abc"));
        assert!(!timing_safe_string_equal(Some("ab"), "abc"));
        assert!(!timing_safe_string_equal(None, "abc"));
        assert!(timing_safe_string_equal(None, ""));
    }

    #[test]
    fn token_resolution_requires_a_dedicated_value() {
        let err = resolve_updater_token(&env(&[])).unwrap_err();
        assert!(err.contains("RAKAZO_UPDATER_TOKEN"), "{err}");

        // Short values are refused outside tests/dev...
        let err = resolve_updater_token(&env(&[(UPDATER_TOKEN_ENV, "short")])).unwrap_err();
        assert!(err.contains("at least 32 characters"), "{err}");

        // ...but accepted where dev secrets are allowed.
        let resolved = resolve_updater_token(&env(&[
            (UPDATER_TOKEN_ENV, "short"),
            ("RAKAZO_ALLOW_DEV_SECRETS", "1"),
        ]))
        .unwrap();
        assert_eq!(resolved, "short");

        // NODE_ENV=test also counts as dev-allowed.
        assert!(
            resolve_updater_token(&env(&[(UPDATER_TOKEN_ENV, "short"), ("NODE_ENV", "test"),]))
                .is_ok()
        );

        // Surrounding whitespace is trimmed, as in the TS source.
        let long = "x".repeat(32);
        let padded = format!("  {long}  ");
        let resolved = resolve_updater_token(&env(&[(UPDATER_TOKEN_ENV, &padded)])).unwrap();
        assert_eq!(resolved, long);
    }

    #[test]
    fn token_resolution_rejects_conflicts_and_placeholders() {
        let long = "committed-secret-value-0123456789";
        let err = resolve_updater_token(&env(&[
            (UPDATER_TOKEN_ENV, long),
            ("BETTER_AUTH_SECRET", long),
        ]))
        .unwrap_err();
        assert!(err.contains("must differ"), "{err}");

        let err = resolve_updater_token(&env(&[(
            UPDATER_TOKEN_ENV,
            "dev-supervisor-token-change-me-32chars",
        )]))
        .unwrap_err();
        assert!(err.contains("placeholder"), "{err}");
    }
}
