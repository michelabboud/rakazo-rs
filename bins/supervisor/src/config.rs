//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/context.ts
//! (startup settings: port, host, token, data dir, Docker socket path)
//! TS source: ~/projects/rakazo/packages/core/src/node/secrets-guard.ts
//! (`resolveSupervisorToken` slice only)

use std::path::{Path, PathBuf};

use crate::spec::{ComputerSpecConfig, EnvLookup};

/// TS secrets-guard placeholder values a dedicated secret must never reuse
/// outside local development.
const DEDICATED_SECRET_PLACEHOLDERS: [&str; 5] = [
    "dev-supervisor-token-change-me-32chars",
    "dev-screen-proxy-secret-change-me-32chars",
    "test-only-meeting-signing-key-change-before-production",
    "replace-with-32-plus-character-supervisor-token",
    "replace-with-32-plus-character-screen-proxy-secret",
];

const DEV_SUPERVISOR_TOKEN_PLACEHOLDER: &str = "dev-supervisor-token-change-me-32chars";

/// TS `isDevSecretAllowed`: explicit opt-in, test runners, or dev/test NODE_ENV.
pub fn is_dev_secret_allowed(env: EnvLookup) -> bool {
    if env("RAKAZO_ALLOW_DEV_SECRETS").as_deref() == Some("1") {
        return true;
    }
    if matches!(env("VITEST").as_deref(), Some("true" | "1")) {
        return true;
    }
    matches!(env("NODE_ENV").as_deref(), Some("development" | "test"))
}

/**
 * TS `resolveSupervisorToken`: SANDBOX_SUPERVISOR_TOKEN trimmed for checks
 * (the raw value is returned, as in TS), must differ from BETTER_AUTH_SECRET
 * and SCREEN_PROXY_SECRET, at least 32 chars outside local development, and
 * falls back to the dev placeholder only where dev secrets are allowed.
 */
pub fn resolve_supervisor_token(env: EnvLookup) -> Result<String, String> {
    let raw = env("SANDBOX_SUPERVISOR_TOKEN");
    let value = raw.as_deref().map(str::trim).unwrap_or_default();
    if value.is_empty() {
        if is_dev_secret_allowed(env) {
            return Ok(DEV_SUPERVISOR_TOKEN_PLACEHOLDER.to_string());
        }
        return Err(
            "Set SANDBOX_SUPERVISOR_TOKEN to a dedicated random supervisor credential.".to_string(),
        );
    }
    if !is_dev_secret_allowed(env) && DEDICATED_SECRET_PLACEHOLDERS.contains(&value) {
        return Err(
            "Replace the SANDBOX_SUPERVISOR_TOKEN placeholder with a dedicated random credential."
                .to_string(),
        );
    }
    for conflict in ["BETTER_AUTH_SECRET", "SCREEN_PROXY_SECRET"] {
        if env(conflict).as_deref() == Some(value) {
            return Err(
                "SANDBOX_SUPERVISOR_TOKEN must differ from BETTER_AUTH_SECRET and SCREEN_PROXY_SECRET."
                    .to_string(),
            );
        }
    }
    if !is_dev_secret_allowed(env) && value.len() < 32 {
        return Err(
            "SANDBOX_SUPERVISOR_TOKEN must be at least 32 characters outside local tests."
                .to_string(),
        );
    }
    Ok(raw.unwrap_or_default())
}

/**
 * TS `resolveDockerSocketPath`: an explicit DOCKER_HOST wins (returns None
 * here meaning "not a unix socket path"), then DOCKER_SOCKET, then the
 * Docker Desktop user socket on macOS, else the platform default.
 */
pub fn resolve_docker_socket_path(
    env: EnvLookup,
    platform: &str,
    home: Option<&str>,
    path_exists: &dyn Fn(&str) -> bool,
) -> Option<String> {
    if env("DOCKER_HOST").is_some() {
        return None;
    }
    if let Some(socket) = env("DOCKER_SOCKET") {
        return Some(socket);
    }
    if platform == "darwin" {
        let home_dir = home.unwrap_or_default();
        let user_socket = format!("{home_dir}/.docker/run/docker.sock");
        if path_exists(&user_socket) {
            return Some(user_socket);
        }
    }
    Some(if platform == "win32" {
        "//./pipe/docker_engine".to_string()
    } else {
        "/var/run/docker.sock".to_string()
    })
}

/// Supervisor startup settings (TS index.ts + context.ts).
#[derive(Clone, Debug)]
pub struct SupervisorConfig {
    /// SUPERVISOR_PORT, default 7091.
    pub port: u16,
    /// SUPERVISOR_HOST, default 127.0.0.1.
    pub host: String,
    /// Resolved SANDBOX_SUPERVISOR_TOKEN.
    pub token: String,
    /// DATA_DIR (default ./data), resolved against the working directory.
    pub data_dir: PathBuf,
    /// SANDBOX_CONTROL_VIA_LOOPBACK=true publishes a loopback control port.
    pub control_via_loopback: bool,
    pub spec: ComputerSpecConfig,
}

impl SupervisorConfig {
    pub fn from_env(env: EnvLookup) -> Result<Self, String> {
        let port_raw = env("SUPERVISOR_PORT").unwrap_or_else(|| "7091".to_string());
        let port: u16 = port_raw.trim().parse().map_err(|_| {
            format!("SUPERVISOR_PORT must be a port number, received \"{port_raw}\"")
        })?;
        let host = env("SUPERVISOR_HOST").unwrap_or_else(|| "127.0.0.1".to_string());
        let token = resolve_supervisor_token(env)?;
        let data_dir_raw = env("DATA_DIR").unwrap_or_else(|| "./data".to_string());
        let data_dir = PathBuf::from(data_dir_raw.trim());
        let data_dir = if data_dir.is_absolute() {
            data_dir
        } else {
            std::env::current_dir()
                .map_err(|e| format!("cannot resolve data directory: {e}"))?
                .join(data_dir)
        };
        // Mount protection mirrors context.ts: the data dir and the Docker
        // socket are protected host paths no computer mount may overlap.
        let socket = resolve_docker_socket_path(
            env,
            std::env::consts::OS,
            env("HOME").as_deref(),
            &|p: &str| Path::new(p).exists(),
        );
        let protected = vec![Some(data_dir.to_string_lossy().into_owned()), socket];
        Ok(Self {
            port,
            host,
            token,
            data_dir,
            control_via_loopback: env("SANDBOX_CONTROL_VIA_LOOPBACK").as_deref() == Some("true"),
            spec: ComputerSpecConfig::from_env(env, &protected)?,
        })
    }

    /// Production env lookup for `main`.
    pub fn from_process_env() -> Result<Self, String> {
        Self::from_env(&|name| std::env::var(name).ok())
    }
}

/**
 * TS `hasValidBearerToken`: case-insensitive `bearer ` scheme, constant-time
 * comparison over the expected token. A missing/non-bearer header supplies
 * the empty candidate.
 */
pub fn has_valid_bearer_token(authorization: Option<&str>, expected_token: &str) -> bool {
    let supplied = match authorization {
        Some(header) if header.len() >= 7 && header[..7].eq_ignore_ascii_case("bearer ") => {
            &header[7..]
        }
        _ => "",
    };
    let expected = expected_token.as_bytes();
    let candidate = supplied.as_bytes();
    // Constant time in the candidate bytes; the length difference is folded
    // in, mirroring TS's equal-length timingSafeEqual guard.
    let mut diff: u8 = if expected.len() == candidate.len() {
        0
    } else {
        1
    };
    for i in 0..expected.len().max(candidate.len()) {
        let a = expected.get(i).copied().unwrap_or(0);
        let b = candidate.get(i).copied().unwrap_or(0);
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn bearer_token_check_mirrors_ts() {
        assert!(has_valid_bearer_token(Some("Bearer secret"), "secret"));
        assert!(has_valid_bearer_token(Some("BEARER secret"), "secret"));
        assert!(!has_valid_bearer_token(Some("Bearer other"), "secret"));
        assert!(!has_valid_bearer_token(Some("secret"), "secret"));
        assert!(!has_valid_bearer_token(None, "secret"));
        assert!(!has_valid_bearer_token(Some("Bearer secret"), "secret2"));
    }

    #[test]
    fn supervisor_token_resolution() {
        // Missing outside dev: hard error naming the variable.
        let env = env_of(&[]);
        assert!(
            resolve_supervisor_token(&env)
                .unwrap_err()
                .contains("SANDBOX_SUPERVISOR_TOKEN")
        );
        // Dev fallback.
        let env = env_of(&[("NODE_ENV", "development")]);
        assert_eq!(
            resolve_supervisor_token(&env).unwrap(),
            "dev-supervisor-token-change-me-32chars"
        );
        // Short token outside dev.
        let env = env_of(&[("SANDBOX_SUPERVISOR_TOKEN", "short")]);
        assert!(
            resolve_supervisor_token(&env)
                .unwrap_err()
                .contains("at least 32")
        );
        // Conflict with BETTER_AUTH_SECRET.
        let long = "01234567890123456789012345678901";
        let env = env_of(&[
            ("SANDBOX_SUPERVISOR_TOKEN", long),
            ("BETTER_AUTH_SECRET", long),
        ]);
        assert!(
            resolve_supervisor_token(&env)
                .unwrap_err()
                .contains("must differ")
        );
        // Valid dedicated token passes (raw value returned).
        let env = env_of(&[("SANDBOX_SUPERVISOR_TOKEN", long)]);
        assert_eq!(resolve_supervisor_token(&env).unwrap(), long);
    }

    #[test]
    fn docker_socket_resolution_order() {
        let env = env_of(&[("DOCKER_HOST", "tcp://localhost:2375")]);
        assert_eq!(
            resolve_docker_socket_path(&env, "linux", None, &|_| true),
            None
        );
        let env = env_of(&[("DOCKER_SOCKET", "/run/custom.sock")]);
        assert_eq!(
            resolve_docker_socket_path(&env, "linux", None, &|_| false),
            Some("/run/custom.sock".to_string())
        );
        let env = env_of(&[]);
        assert_eq!(
            resolve_docker_socket_path(&env, "linux", None, &|_| false),
            Some("/var/run/docker.sock".to_string())
        );
        assert_eq!(
            resolve_docker_socket_path(&env, "darwin", Some("/Users/x"), &|p| p
                == "/Users/x/.docker/run/docker.sock"),
            Some("/Users/x/.docker/run/docker.sock".to_string())
        );
    }
}
