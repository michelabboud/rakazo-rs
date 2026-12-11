//! TS source: ~/projects/rakazo/infra/updater/src/updater-logic.ts
//! (`resolveUpdaterConfig`, constants, `scheduledImageEnvironment`,
//! `upToDateRecord`).
//!
//! The deployment directory must be an absolute host path because Compose
//! derives every relative bind mount from it. Compose files are relative to
//! the deploy directory and may never escape it; extra update services are
//! appended to the built-in recreate set and may never include the updater
//! itself.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Serialize;

use crate::compose::{
    OFFICIAL_SERVER_IMAGE, RECREATED_SERVICES, image_ref, is_valid_compose_project_name,
    resolve_compose_project_name,
};
use crate::envfile::read_env_assignment;
use crate::errors::UpdaterError;
use crate::secrets::resolve_updater_token;

pub const APPLICATION_IMAGE_ENV: &str = "RAKAZO_IMAGE";
pub const COMPUTER_IMAGE_ENV: &str = "RAKAZO_COMPUTER_IMAGE";
pub const OFFICIAL_COMPUTER_IMAGE: &str = "ghcr.io/elie222/rakazo/computer";
pub const DEFAULT_UPDATER_PORT: u16 = 7092;
pub const DEFAULT_COMPOSE_FILE: &str = "infra/compose/docker-compose.prod.yml";
pub const DEFAULT_COMPOSE_PATH_SEPARATOR: &str = ":";
// Runtime-state computer-image pins (runtime-state.ts), deferred with that
// module; kept here so the env names stay discoverable in one place.
#[allow(dead_code)]
pub const COMPUTER_TAG_ENV: &str = "RAKAZO_COMPUTER_IMAGE_TAG";
#[allow(dead_code)]
pub const PREVIOUS_COMPUTER_TAG_ENV: &str = "RAKAZO_COMPUTER_IMAGE_TAG_PREVIOUS";

#[derive(Debug, Clone)]
pub struct UpdaterConfig {
    /// Bind-mounted at the same absolute path it has on the host.
    pub deploy_dir: PathBuf,
    /// Overlay order, absolute. Each becomes its own `--file`.
    pub compose_files: Vec<PathBuf>,
    /// Services the update pulls, recreates and rolls back.
    pub update_services: Vec<String>,
    pub env_file: PathBuf,
    /// Passed as `docker compose -p`.
    pub project_name: String,
    pub image: String,
    // Read by the deferred scheduled/runtime-state paths.
    #[allow(dead_code)]
    pub computer_image: String,
    pub token: String,
    pub host: String,
    pub port: u16,
    /// Zero disables scheduled updates, including when the updater profile
    /// is enabled.
    pub auto_update_interval_ms: u64,
    pub auto_update_disabled_reason: Option<String>,
}

fn env_trimmed<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key).map(|value| value.trim())
}

fn parse_js_number(text: &str) -> Option<f64> {
    // Mirrors JS `Number(...)` closely enough for env values: surrounding
    // whitespace already trimmed by callers; empty string is 0 there.
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    trimmed.parse::<f64>().ok()
}

fn is_service_name(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_alphanumeric())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

pub fn resolve_updater_config(env: &BTreeMap<String, String>) -> Result<UpdaterConfig, String> {
    let deploy_dir_raw = env_trimmed(env, "RAKAZO_DEPLOY_DIR").unwrap_or("");
    if deploy_dir_raw.is_empty() || !deploy_dir_raw.starts_with('/') {
        return Err(
            "Set RAKAZO_DEPLOY_DIR to the absolute path of the deployment directory.".to_string(),
        );
    }
    let deploy_dir = PathBuf::from(deploy_dir_raw);

    let image = env_trimmed(env, APPLICATION_IMAGE_ENV)
        .filter(|value| !value.is_empty())
        .unwrap_or(OFFICIAL_SERVER_IMAGE)
        .to_string();
    if !crate::compose::is_valid_image_name(&image) {
        return Err(format!("RAKAZO_IMAGE is not a usable image name: {image}"));
    }

    let separator = env_trimmed(env, "COMPOSE_PATH_SEPARATOR")
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_COMPOSE_PATH_SEPARATOR)
        .to_string();
    let compose_files_raw = env_trimmed(env, "RAKAZO_COMPOSE_FILE")
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_COMPOSE_FILE);
    let compose_entries: Vec<String> = compose_files_raw
        .split(&separator)
        .map(|entry| entry.trim().to_string())
        .filter(|entry| !entry.is_empty())
        .collect();
    if compose_entries.is_empty() {
        return Err("RAKAZO_COMPOSE_FILE must name at least one Compose file.".to_string());
    }
    for entry in &compose_entries {
        if entry.starts_with('/') || entry.split('/').any(|part| part == "..") {
            return Err(
                "RAKAZO_COMPOSE_FILE must list paths inside the deployment directory.".to_string(),
            );
        }
    }

    let extra_services: Vec<String> = env
        .get("RAKAZO_UPDATE_SERVICES")
        .map(|value| value.as_str())
        .unwrap_or("")
        .split(',')
        .map(|entry| entry.trim().to_string())
        .filter(|entry| !entry.is_empty())
        .collect();
    for service in &extra_services {
        if !is_service_name(service) {
            return Err(format!(
                "RAKAZO_UPDATE_SERVICES contains an unusable service name: {service}"
            ));
        }
        if service == "updater" {
            return Err(
                "RAKAZO_UPDATE_SERVICES must not contain the updater: it cannot recreate itself mid-update."
                    .to_string(),
            );
        }
    }
    let mut update_services: Vec<String> =
        RECREATED_SERVICES.iter().map(|s| s.to_string()).collect();
    for service in extra_services {
        if !update_services.contains(&service) {
            update_services.push(service);
        }
    }

    let port_value = env
        .get("RAKAZO_UPDATER_PORT")
        .map(|value| parse_js_number(value))
        .unwrap_or(Some(DEFAULT_UPDATER_PORT as f64));
    let port = match port_value {
        Some(value) if value.fract() == 0.0 && (1.0..=65_535.0).contains(&value) => value as u16,
        _ => return Err("RAKAZO_UPDATER_PORT is not a port number.".to_string()),
    };

    let hours_text = env_trimmed(env, "RAKAZO_AUTO_UPDATE_INTERVAL_HOURS")
        .filter(|value| !value.is_empty())
        .unwrap_or("0");
    let hours = match parse_js_number(hours_text) {
        Some(value) if value.fract() == 0.0 && (0.0..=168.0).contains(&value) => value as u64,
        _ => {
            return Err(
                "RAKAZO_AUTO_UPDATE_INTERVAL_HOURS must be 0 (disabled) or 1–168.".to_string(),
            );
        }
    };

    let computer_image = env_trimmed(env, COMPUTER_IMAGE_ENV)
        .filter(|value| !value.is_empty())
        .unwrap_or(OFFICIAL_COMPUTER_IMAGE)
        .to_string();
    let mirrored_computer = update_services.iter().any(|s| s == "computer")
        && computer_image != OFFICIAL_COMPUTER_IMAGE;
    let auto_update_disabled_reason = if hours > 0
        && (image != OFFICIAL_SERVER_IMAGE || mirrored_computer)
    {
        Some(
            "Scheduled updates require the official stable release images for the app and managed computer. Scheduling is disabled; manual controls remain available."
                .to_string(),
        )
    } else {
        None
    };

    let project_name = resolve_compose_project_name(env)?;
    if !is_valid_compose_project_name(&project_name) {
        return Err(format!(
            "Refusing an unusable Compose project name: {project_name}"
        ));
    }
    let token = resolve_updater_token(env)?;
    let host = env_trimmed(env, "RAKAZO_UPDATER_HOST")
        .filter(|value| !value.is_empty())
        .unwrap_or("127.0.0.1")
        .to_string();

    Ok(UpdaterConfig {
        auto_update_interval_ms: if auto_update_disabled_reason.is_none() {
            hours * 60 * 60 * 1_000
        } else {
            0
        },
        auto_update_disabled_reason,
        deploy_dir: deploy_dir.clone(),
        compose_files: compose_entries
            .iter()
            .map(|entry| deploy_dir.join(entry))
            .collect(),
        update_services,
        env_file: deploy_dir.join(".env"),
        project_name,
        image,
        computer_image,
        token,
        host,
        port,
    })
}

/// One planned update as reported in run records (`ServerUpdateRun` in
/// `@rakazo/contracts`, clients/server-updates.ts).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerUpdateStep {
    pub id: String,
    pub label: String,
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub output: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerUpdateRun {
    pub started_at: String,
    pub finished_at: Option<String>,
    pub ok: bool,
    pub from_commit: Option<String>,
    pub to_commit: Option<String>,
    pub from_tag: Option<String>,
    pub to_tag: Option<String>,
    pub strategy: Option<String>,
    pub repo_url: String,
    pub branch: String,
    pub restart: String,
    pub restart_advice: String,
    pub error: Option<String>,
    pub steps: Vec<ServerUpdateStep>,
}

pub fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

pub fn up_to_date_record(
    repo_url: &str,
    branch: &str,
    tag: &str,
    strategy: &str,
    commit: Option<String>,
) -> ServerUpdateRun {
    let now = now_iso();
    ServerUpdateRun {
        started_at: now.clone(),
        finished_at: Some(now),
        ok: true,
        from_commit: commit.clone(),
        to_commit: commit,
        from_tag: Some(tag.to_string()),
        to_tag: Some(tag.to_string()),
        strategy: Some(strategy.to_string()),
        repo_url: repo_url.to_string(),
        branch: branch.to_string(),
        restart: "not-required".to_string(),
        restart_advice: format!("Already running {tag}; nothing was changed."),
        error: None,
        steps: Vec::new(),
    }
}

/// Validates that scheduled work may only use official stable image
/// repositories. Ported from `scheduledImageEnvironment`; the scheduled
/// apply path currently refuses before reaching this (runtime-state.ts is
/// deferred), so this guards any future scheduled caller.
// Ported for the scheduled-apply path; becomes load-bearing when
// runtime-state verification lands (see engine::apply_scheduled).
#[allow(dead_code)]
pub fn scheduled_image_environment(
    config: &UpdaterConfig,
    env_contents: &str,
) -> Result<BTreeMap<String, String>, UpdaterError> {
    let image = read_env_assignment(env_contents, APPLICATION_IMAGE_ENV)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OFFICIAL_SERVER_IMAGE.to_string());
    let computer = read_env_assignment(env_contents, COMPUTER_IMAGE_ENV)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OFFICIAL_COMPUTER_IMAGE.to_string());
    let managed_computer = config.update_services.iter().any(|s| s == "computer");
    if config.image != OFFICIAL_SERVER_IMAGE
        || image != OFFICIAL_SERVER_IMAGE
        || (managed_computer && computer != OFFICIAL_COMPUTER_IMAGE)
    {
        return Err(UpdaterError::refused(
            "Scheduled updates require official stable image repositories in the deployment environment. Review image configuration and restart the updater after changes.",
        ));
    }
    let mut out = BTreeMap::new();
    out.insert(APPLICATION_IMAGE_ENV.to_string(), image);
    if managed_computer {
        out.insert(COMPUTER_IMAGE_ENV.to_string(), computer);
    }
    Ok(out)
}

pub fn config_image_ref(config: &UpdaterConfig, tag: &str) -> Result<String, String> {
    image_ref(&config.image, tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_env() -> BTreeMap<String, String> {
        [
            ("RAKAZO_DEPLOY_DIR", "/srv/rakazo"),
            (
                "RAKAZO_UPDATER_TOKEN",
                "unit-test-updater-token-value-0123456789",
            ),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    #[test]
    fn defaults_match_the_compose_service() {
        let config = resolve_updater_config(&base_env()).unwrap();
        assert_eq!(config.port, 7092);
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.deploy_dir, PathBuf::from("/srv/rakazo"));
        assert_eq!(
            config.compose_files,
            vec![PathBuf::from(
                "/srv/rakazo/infra/compose/docker-compose.prod.yml"
            )]
        );
        assert_eq!(config.env_file, PathBuf::from("/srv/rakazo/.env"));
        assert_eq!(config.update_services, vec!["api", "worker", "web"]);
        assert_eq!(config.project_name, "rakazo-prod");
        assert_eq!(config.auto_update_interval_ms, 0);
    }

    #[test]
    fn rejects_relative_deploy_dir_and_escaping_compose_files() {
        let mut env = base_env();
        env.insert("RAKAZO_DEPLOY_DIR".into(), "relative/path".into());
        assert!(resolve_updater_config(&env).is_err());

        let mut env = base_env();
        env.insert("RAKAZO_DEPLOY_DIR".into(), "".into());
        assert!(resolve_updater_config(&env).is_err());

        for bad in ["/etc/passwd", "../secret.yml", "a/../../b.yml"] {
            let mut env = base_env();
            env.insert("RAKAZO_COMPOSE_FILE".into(), bad.into());
            let err = resolve_updater_config(&env).unwrap_err();
            assert!(err.contains("inside the deployment"), "{bad}: {err}");
        }

        let mut env = base_env();
        env.insert("RAKAZO_COMPOSE_FILE".into(), "  ".into());
        // Blank falls back to the default file, as in the TS source.
        assert!(resolve_updater_config(&env).is_ok());
    }

    #[test]
    fn compose_file_lists_split_on_the_separator() {
        let mut env = base_env();
        env.insert("RAKAZO_COMPOSE_FILE".into(), "base.yml:overlay.yml".into());
        let config = resolve_updater_config(&env).unwrap();
        assert_eq!(
            config.compose_files,
            vec![
                PathBuf::from("/srv/rakazo/base.yml"),
                PathBuf::from("/srv/rakazo/overlay.yml"),
            ]
        );

        let mut env = base_env();
        env.insert("COMPOSE_PATH_SEPARATOR".into(), ";".into());
        env.insert("RAKAZO_COMPOSE_FILE".into(), "a.yml;b.yml".into());
        assert_eq!(resolve_updater_config(&env).unwrap().compose_files.len(), 2);
    }

    #[test]
    fn extra_services_append_but_never_include_updater() {
        let mut env = base_env();
        env.insert("RAKAZO_UPDATE_SERVICES".into(), "supervisor,api".into());
        let config = resolve_updater_config(&env).unwrap();
        assert_eq!(
            config.update_services,
            vec!["api", "worker", "web", "supervisor"]
        );

        let mut env = base_env();
        env.insert("RAKAZO_UPDATE_SERVICES".into(), "updater".into());
        let err = resolve_updater_config(&env).unwrap_err();
        assert!(err.contains("cannot recreate itself"), "{err}");

        let mut env = base_env();
        env.insert("RAKAZO_UPDATE_SERVICES".into(), "bad name".into());
        assert!(resolve_updater_config(&env).is_err());
    }

    #[test]
    fn port_and_hours_validated_like_js_numbers() {
        for bad in ["0", "65536", "-1", "abc", "7092.5"] {
            let mut env = base_env();
            env.insert("RAKAZO_UPDATER_PORT".into(), bad.into());
            assert!(resolve_updater_config(&env).is_err(), "{bad}");
        }
        let mut env = base_env();
        env.insert("RAKAZO_UPDATER_PORT".into(), "7093".into());
        assert_eq!(resolve_updater_config(&env).unwrap().port, 7093);

        for bad in ["-1", "169", "1.5", "soon"] {
            let mut env = base_env();
            env.insert("RAKAZO_AUTO_UPDATE_INTERVAL_HOURS".into(), bad.into());
            assert!(resolve_updater_config(&env).is_err(), "{bad}");
        }
    }

    #[test]
    fn mirroring_an_image_disables_scheduling_not_manual_controls() {
        let mut env = base_env();
        env.insert(
            "RAKAZO_IMAGE".into(),
            "registry.example.com/mirror/app".into(),
        );
        env.insert("RAKAZO_AUTO_UPDATE_INTERVAL_HOURS".into(), "6".into());
        let config = resolve_updater_config(&env).unwrap();
        assert_eq!(config.auto_update_interval_ms, 0);
        assert!(
            config
                .auto_update_disabled_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("manual controls"))
        );

        let mut env = base_env();
        env.insert(
            "RAKAZO_COMPUTER_IMAGE".into(),
            "registry.example.com/mirror/computer".into(),
        );
        env.insert(
            "RAKAZO_UPDATE_SERVICES".into(),
            "supervisor,computer".into(),
        );
        env.insert("RAKAZO_AUTO_UPDATE_INTERVAL_HOURS".into(), "6".into());
        let config = resolve_updater_config(&env).unwrap();
        assert!(
            config
                .auto_update_disabled_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("managed computer"))
        );
    }

    #[test]
    fn scheduled_environment_requires_official_repositories() {
        let config = resolve_updater_config(&base_env()).unwrap();
        let env = scheduled_image_environment(&config, "OTHER=1\n").unwrap();
        assert_eq!(
            env.get(APPLICATION_IMAGE_ENV).map(String::as_str),
            Some(OFFICIAL_SERVER_IMAGE)
        );
        let err =
            scheduled_image_environment(&config, "RAKAZO_IMAGE=registry.example.com/mirror/app\n")
                .unwrap_err();
        assert_eq!(err.status_code(), 400);
    }
}
