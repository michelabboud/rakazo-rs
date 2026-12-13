use std::time::Duration;

use tokio::process::Command;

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
