use std::time::Duration;

use tokio::process::Command;

#[tokio::test]
async fn production_requires_encryption_key_before_binding() {
    for key in [None, Some("  "), Some("dev-encryption-key")] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rakazo-api"));
        command
            .env_clear()
            .env("NODE_ENV", "production")
            .env("API_PORT", "0")
            .env("WEB_ORIGIN", "not-an-origin")
            .kill_on_drop(true);
        if let Some(key) = key {
            command.env("ENCRYPTION_KEY", key);
        }
        let output = tokio::time::timeout(Duration::from_secs(10), command.output())
            .await
            .expect("invalid encryption configuration must exit before serving")
            .expect("API process must start");
        assert!(!output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("ENCRYPTION_KEY is required in production"));
        assert!(!stdout.contains("api bind failed") && !stdout.contains("rakazo-api listening"));
        assert!(!stdout.contains("dev-encryption-key") && !stderr.contains("dev-encryption-key"));
    }
}

#[tokio::test]
async fn invalid_required_origins_stop_startup_before_binding() {
    for setting in ["WEB_ORIGIN", "RAKAZO_WEB_ORIGIN", "BETTER_AUTH_URL"] {
        let invalid = "https://fixture@invalid.example.test:invalid";
        let mut command = Command::new(env!("CARGO_BIN_EXE_rakazo-api"));
        command
            .env_clear()
            .env("API_PORT", "0")
            .env(setting, invalid)
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(5), command.output())
            .await
            .expect("invalid origin configuration must exit before serving")
            .expect("API process must start");
        assert!(!output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("{setting} must be an absolute HTTP(S) URL")),
            "startup error must name {setting}"
        );
        assert!(!stdout.contains(invalid) && !stderr.contains(invalid));
        assert!(!stdout.contains("api bind failed") && !stdout.contains("rakazo-api listening"));
    }
}

#[tokio::test]
async fn production_rejects_configuration_that_would_leave_other_writes_unsealed() {
    let hex_key = "97".repeat(32);
    let raw_key = "fixture raw key material";
    let broken_master = "invalid fixture master configuration";
    let dev_auth = "dev-secret-change-me-please-32chars";
    let auth_secret = "fixture production auth key material";
    for (key, masters, auth, expected) in [
        (
            hex_key.as_str(),
            None,
            None,
            "BETTER_AUTH_SECRET is required in production",
        ),
        (
            hex_key.as_str(),
            None,
            Some(dev_auth),
            "BETTER_AUTH_SECRET is required in production",
        ),
        (
            hex_key.as_str(),
            Some(broken_master),
            Some(auth_secret),
            "ENCRYPTION_MASTER_KEYS",
        ),
        (
            raw_key,
            None,
            Some(auth_secret),
            "WEB_ORIGIN must be an absolute HTTP(S) URL",
        ),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rakazo-api"));
        command
            .env_clear()
            .env("NODE_ENV", "production")
            .env("WEB_ORIGIN", "not-an-origin")
            .env("ENCRYPTION_KEY", key)
            .kill_on_drop(true);
        if let Some(masters) = masters {
            command.env("ENCRYPTION_MASTER_KEYS", masters);
        }
        if let Some(auth) = auth {
            command.env("BETTER_AUTH_SECRET", auth);
        }
        let output = tokio::time::timeout(Duration::from_secs(10), command.output())
            .await
            .expect("API exits before binding")
            .expect("API process must start");
        assert!(!output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected));
        for value in [key, broken_master, dev_auth, auth_secret] {
            assert!(!stdout.contains(value) && !stderr.contains(value));
        }
    }
}

#[tokio::test]
async fn postgres_requires_secrets_unless_development_is_declared() {
    for (settings, refused) in [
        (vec![], true),
        (vec![("NODE_ENV", "prod")], true),
        (vec![("RAKAZO_ALLOW_DEV_SECRETS", "0")], true),
        (
            vec![("NODE_ENV", "production"), ("RAKAZO_ALLOW_DEV_SECRETS", "1")],
            true,
        ),
        (vec![("NODE_ENV", "development")], false),
        (vec![("NODE_ENV", "test")], false),
        (vec![("RAKAZO_ALLOW_DEV_SECRETS", "1")], false),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rakazo-api"));
        command
            .env_clear()
            .env("API_PORT", "0")
            .env("RAKAZO_STORE", "postgres")
            // Nothing listens here; the pool connects lazily.
            .env("DATABASE_URL", "postgres://nobody@127.0.0.1:9/none")
            .env("WEB_ORIGIN", "not-an-origin")
            .envs(settings.iter().copied())
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(30), command.output())
            .await
            .expect("API exits before binding")
            .expect("API process must start");
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected = if refused {
            "ENCRYPTION_KEY is required in production"
        } else {
            "WEB_ORIGIN must be an absolute HTTP(S) URL"
        };
        assert!(stderr.contains(expected), "{settings:?}: {stderr}");
    }
}
