//! TS source: ~/projects/rakazo/infra/updater/src/runtime-state.ts
//! (`readManualComputer`, `readComputerSelection`, `readRollbackComputer`,
//! `cacheComputerImage`, `readScheduledRuntime`, `readScheduledComputer`,
//! `cacheRuntimeBaseline`).
//!
//! Read-only verification of what is actually running: the supervisor's
//! selected computer image (manual plan/apply/rollback) and the running
//! fleet's published-release baseline (scheduled applies). Missing or
//! malformed inspection always refuses or reports non-uniform state —
//! never "up to date" and never recovery-eligible.

use sha2::{Digest, Sha256};

use crate::compose::{
    RemoteRelease, commit_image_tag, image_ref, is_valid_image_tag, select_latest_release,
};
use crate::config::{
    COMPUTER_IMAGE_ENV, COMPUTER_TAG_ENV, OFFICIAL_COMPUTER_IMAGE, PREVIOUS_COMPUTER_TAG_ENV,
    UpdaterConfig,
};
use crate::envfile::read_env_assignment;
use crate::errors::UpdaterError;
use crate::runner::{CommandResult, RunOptions, SharedRunner};
use crate::validation::is_git_commit;

const READ_TIMEOUT_MS: u64 = 120_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeService {
    pub service: String,
    pub id: String,
    pub commit: String,
    pub image_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeBaseline {
    pub commit: String,
    pub tag: String,
    pub image_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeState {
    pub services: Vec<RuntimeService>,
    pub missing: Vec<String>,
    pub baseline: RuntimeBaseline,
    pub uniform: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputerTagChange {
    pub from_tag: String,
    pub restore_tag: String,
    pub source_available: bool,
    pub previous_tag: Option<String>,
    pub to_tag: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputerState {
    pub tags: ComputerTagChange,
    pub env_tag: String,
    pub current: bool,
    pub uniform: bool,
}

fn refuse(message: impl Into<String>) -> UpdaterError {
    UpdaterError::refused(message.into())
}

async fn run_read(
    runner: &SharedRunner,
    config: &UpdaterConfig,
    args: Vec<String>,
) -> CommandResult {
    runner
        .run(
            "docker",
            &args,
            &RunOptions {
                cwd: config.deploy_dir.clone(),
                timeout_ms: READ_TIMEOUT_MS,
                env: None,
            },
        )
        .await
}

fn is_sha256_image_id(value: &str) -> bool {
    value.len() == 7 + 64
        && value.starts_with("sha256:")
        && value[7..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn is_container_id(value: &str) -> bool {
    (12..=64).contains(&value.len())
        && value
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn split_ids(stdout: &str) -> Vec<String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split_whitespace().map(str::to_string).collect()
    }
}

fn computer_image(env: &str) -> String {
    read_env_assignment(env, COMPUTER_IMAGE_ENV)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OFFICIAL_COMPUTER_IMAGE.to_string())
}

async fn supervisor_ids(
    config: &UpdaterConfig,
    runner: &SharedRunner,
) -> Result<Vec<String>, UpdaterError> {
    let selected = run_read(
        runner,
        config,
        vec![
            "ps".to_string(),
            "--filter".to_string(),
            format!("label=com.docker.compose.project={}", config.project_name),
            "--filter".to_string(),
            "label=com.docker.compose.service=supervisor".to_string(),
            "--format".to_string(),
            "{{.ID}}".to_string(),
        ],
    )
    .await;
    let ids = split_ids(&selected.stdout);
    if !selected.ok || ids.iter().any(|id| !is_container_id(id)) {
        return Err(refuse(
            "Could not identify the running supervisor before updating.",
        ));
    }
    Ok(ids)
}

/// The manual computer selection: what the running supervisors selected,
/// whether that source is uniform and locally cached, and whether it is
/// already at `target_tag`.
pub async fn read_manual_computer(
    config: &UpdaterConfig,
    env: &str,
    target_tag: &str,
    runner: &SharedRunner,
) -> Result<Option<ComputerState>, UpdaterError> {
    if !config.update_services.iter().any(|s| s == "computer") {
        return Ok(None);
    }
    let ids = supervisor_ids(config, runner).await?;
    Ok(Some(
        read_computer_selection(config, env, target_tag, &ids, runner).await?,
    ))
}

async fn read_computer_selection(
    config: &UpdaterConfig,
    env: &str,
    target_tag: &str,
    ids: &[String],
    runner: &SharedRunner,
) -> Result<ComputerState, UpdaterError> {
    if !config.update_services.iter().any(|s| s == "supervisor") {
        return Err(refuse(
            "Managing computer updates also requires supervisor in RAKAZO_UPDATE_SERVICES.",
        ));
    }
    let image = computer_image(env);
    let env_tag = read_env_assignment(env, COMPUTER_TAG_ENV)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "latest".to_string());
    if !is_valid_image_tag(&env_tag) {
        return Err(refuse("The configured computer image tag is invalid."));
    }
    let mut tags: Vec<String> = Vec::new();
    for id in ids {
        let selected = run_read(
            runner,
            config,
            vec![
                "exec".to_string(),
                id.clone(),
                "node".to_string(),
                "-p".to_string(),
                format!("process.env.{COMPUTER_IMAGE_ENV}"),
            ],
        )
        .await;
        let value = selected.stdout.trim();
        let tag = value
            .strip_prefix(&format!("{image}:"))
            .unwrap_or("")
            .to_string();
        if !selected.ok || !is_valid_image_tag(&tag) {
            return Err(refuse(
                "Could not verify the supervisor's computer image before updating.",
            ));
        }
        tags.push(tag);
    }
    let from_tag = tags.first().cloned().unwrap_or_else(|| env_tag.clone());
    let local_ref = image_ref(&image, &from_tag)
        .map_err(|error| refuse(format!("Could not verify the supervisor's computer image before updating. {error}")))?;
    let local = run_read(
        runner,
        config,
        vec![
            "image".to_string(),
            "inspect".to_string(),
            local_ref,
            "--format".to_string(),
            "{{.Id}}".to_string(),
        ],
    )
    .await;
    let available = local.ok && is_sha256_image_id(local.stdout.trim());
    let uniform = !tags.is_empty() && tags.iter().all(|tag| tag == &from_tag) && available;
    let current = uniform && tags.iter().all(|tag| tag == target_tag);
    Ok(ComputerState {
        tags: ComputerTagChange {
            from_tag,
            restore_tag: env_tag.clone(),
            source_available: uniform,
            previous_tag: read_env_assignment(env, PREVIOUS_COMPUTER_TAG_ENV),
            to_tag: target_tag.to_string(),
        },
        env_tag,
        current,
        uniform,
    })
}

/// Rollback requires the previous computer image to be cached locally;
/// the returned tag change targets that previous tag.
pub async fn read_rollback_computer(
    config: &UpdaterConfig,
    env: &str,
    runner: &SharedRunner,
) -> Result<Option<ComputerTagChange>, UpdaterError> {
    if !config.update_services.iter().any(|s| s == "computer") {
        return Ok(None);
    }
    let previous_tag = read_env_assignment(env, PREVIOUS_COMPUTER_TAG_ENV)
        .filter(|value| !value.is_empty())
        .unwrap_or_default();
    if !is_valid_image_tag(&previous_tag) {
        return Err(refuse(
            "Rollback requires a valid previous computer image pin. Restore the matching cached computer pin or repair the application and computer images manually before retrying. Nothing was recreated.",
        ));
    }
    let image = computer_image(env);
    let inspected_ref = image_ref(&image, &previous_tag).map_err(|error| {
        refuse(format!(
            "The previous computer image is not cached locally. Restore it before retrying rollback. Nothing was recreated. {error}"
        ))
    })?;
    let previous = run_read(
        runner,
        config,
        vec![
            "image".to_string(),
            "inspect".to_string(),
            inspected_ref,
            "--format".to_string(),
            "{{.Id}}".to_string(),
        ],
    )
    .await;
    if !previous.ok || !is_sha256_image_id(previous.stdout.trim()) {
        return Err(refuse(
            "The previous computer image is not cached locally. Restore it before retrying rollback. Nothing was recreated.",
        ));
    }
    let manual = read_manual_computer(config, env, &previous_tag, runner).await?;
    Ok(manual.map(|state| state.tags))
}

fn computer_cache_prefix(project_name: &str) -> String {
    let digest = Sha256::digest(project_name.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("cached-{}-", &hex[..16])
}

/// Tag the locally cached source computer image under a cache tag so a
/// failed recreate can restore the exact bytes that were running.
/// Returns the cache tag.
pub async fn cache_computer_image(
    config: &UpdaterConfig,
    env: &str,
    tag: &str,
    runner: &SharedRunner,
) -> Result<String, UpdaterError> {
    let refusal = || refuse("Could not cache the previous computer image. Nothing was recreated.");
    let image = computer_image(env);
    let inspected_ref = image_ref(&image, tag).map_err(|_| refusal())?;
    let inspected = run_read(
        runner,
        config,
        vec![
            "image".to_string(),
            "inspect".to_string(),
            inspected_ref,
            "--format".to_string(),
            "{{.Id}}".to_string(),
        ],
    )
    .await;
    let id = inspected.stdout.trim().to_string();
    if !inspected.ok || !is_sha256_image_id(&id) {
        return Err(refusal());
    }
    let cached_tag = format!("{}{}", computer_cache_prefix(&config.project_name), &id[7..]);
    let cache_ref = image_ref(&image, &cached_tag).map_err(|_| refusal())?;
    let tagged = run_read(
        runner,
        config,
        vec![
            "image".to_string(),
            "tag".to_string(),
            id,
            cache_ref,
        ],
    )
    .await;
    if !tagged.ok {
        return Err(refusal());
    }
    Ok(cached_tag)
}

/// Running application images establish the source baseline for
/// scheduled updates, independently of `.env` pins.
pub async fn read_scheduled_runtime(
    config: &UpdaterConfig,
    releases: &[RemoteRelease],
    runner: &SharedRunner,
) -> Result<RuntimeState, UpdaterError> {
    let mut services: Vec<RuntimeService> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for service in config
        .update_services
        .iter()
        .filter(|service| service.as_str() != "computer")
    {
        let containers = run_read(
            runner,
            config,
            vec![
                "ps".to_string(),
                "--filter".to_string(),
                format!("label=com.docker.compose.project={}", config.project_name),
                "--filter".to_string(),
                format!("label=com.docker.compose.service={service}"),
                "--format".to_string(),
                "{{.ID}}".to_string(),
            ],
        )
        .await;
        let ids = split_ids(&containers.stdout);
        if !containers.ok || ids.iter().any(|id| !is_container_id(id)) {
            return Err(refuse(format!(
                "Could not identify the running {service}; scheduled updates were refused."
            )));
        }
        if ids.is_empty() {
            if service == "api" {
                return Err(refuse(
                    "Could not identify the running API; scheduled updates were refused.",
                ));
            }
            missing.push(service.clone());
        }
        for id in ids {
            let source = run_read(
                runner,
                config,
                vec![
                    "exec".to_string(),
                    id.clone(),
                    "node".to_string(),
                    "-p".to_string(),
                    "process.env.GIT_SHA".to_string(),
                ],
            )
            .await;
            let commit = source.stdout.trim().to_string();
            let published: Vec<RemoteRelease> = releases
                .iter()
                .filter(|release| release.commit == commit)
                .cloned()
                .collect();
            if !source.ok
                || !is_git_commit(&commit)
                || select_latest_release(&published).is_none()
            {
                return Err(refuse(format!(
                    "The running {service} could not be verified as a published stable release. Scheduled updates were refused to avoid downgrading an edge or unknown build. Review release notes and migrate to stable manually first."
                )));
            }
            let inspected = run_read(
                runner,
                config,
                vec![
                    "inspect".to_string(),
                    id.clone(),
                    "--format".to_string(),
                    "{{.Image}}".to_string(),
                ],
            )
            .await;
            let image_id = inspected.stdout.trim().to_string();
            if !inspected.ok || !is_sha256_image_id(&image_id) {
                return Err(refuse(format!(
                    "Could not verify the running {service} image ID."
                )));
            }
            services.push(RuntimeService {
                service: service.clone(),
                id,
                commit,
                image_id,
            });
        }
    }
    let matching: Vec<RemoteRelease> = releases
        .iter()
        .filter(|release| services.iter().any(|s| s.commit == release.commit))
        .cloned()
        .collect();
    let baseline = select_latest_release(&matching);
    let baseline_commit = baseline.as_ref().map(|b| b.commit.clone());
    let source = baseline_commit
        .as_ref()
        .and_then(|commit| services.iter().find(|s| &s.commit == commit));
    let (Some(baseline), Some(source)) = (baseline, source) else {
        return Err(refuse("Could not establish a running stable baseline."));
    };
    let source_image_id = source.image_id.clone();
    let uniform = missing.is_empty()
        && services
            .iter()
            .all(|s| s.commit == baseline.commit && s.image_id == source_image_id);
    Ok(RuntimeState {
        services,
        missing,
        baseline: RuntimeBaseline {
            tag: commit_image_tag(&baseline.commit)?,
            commit: baseline.commit,
            image_id: source_image_id,
        },
        uniform,
    })
}

pub async fn read_scheduled_computer(
    config: &UpdaterConfig,
    state: &RuntimeState,
    env: &str,
    target_tag: &str,
    runner: &SharedRunner,
) -> Result<Option<ComputerState>, UpdaterError> {
    if !config.update_services.iter().any(|s| s == "computer") {
        return Ok(None);
    }
    let image = computer_image(env);
    if image != OFFICIAL_COMPUTER_IMAGE {
        return Err(refuse(
            "Scheduled computer updates require the official computer image; manual controls remain available.",
        ));
    }
    let ids: Vec<String> = state
        .services
        .iter()
        .filter(|s| s.service == "supervisor")
        .map(|s| s.id.clone())
        .collect();
    Ok(Some(
        read_computer_selection(config, env, target_tag, &ids, runner).await?,
    ))
}

/// Cache the published baseline image without assigning source-built
/// bytes to the shared release tag.
pub async fn cache_runtime_baseline(
    config: &UpdaterConfig,
    state: &RuntimeState,
    runner: &SharedRunner,
) -> Result<(), UpdaterError> {
    let reference = image_ref(&config.image, &state.baseline.tag)
        .map_err(|error| refuse(format!("Could not cache the published running release image. {error}")))?;
    let inspect_args = || {
        vec![
            "image".to_string(),
            "inspect".to_string(),
            reference.clone(),
            "--format".to_string(),
            "{{.Id}}".to_string(),
        ]
    };
    let mut published = run_read(runner, config, inspect_args()).await;
    if !published.ok {
        let pulled = run_read(
            runner,
            config,
            vec!["pull".to_string(), reference.clone()],
        )
        .await;
        if !pulled.ok {
            return Err(refuse("Could not cache the published running release image."));
        }
        published = run_read(runner, config, inspect_args()).await;
    }
    if !published.ok || published.stdout.trim() != state.baseline.image_id {
        return Err(refuse(
            "The running image differs from the published source-commit image. Migrate this source-built or overridden deployment to published stable images manually before scheduling updates.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::config::OFFICIAL_COMPUTER_IMAGE;
    use crate::runner::test_support::{FakeRunner, Handler};

    const SHA: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn config(services: &[&str]) -> UpdaterConfig {
        UpdaterConfig {
            deploy_dir: PathBuf::from("/srv/rakazo"),
            compose_files: Vec::new(),
            update_services: services.iter().map(|s| s.to_string()).collect(),
            env_file: PathBuf::from("/srv/rakazo/.env"),
            project_name: "rakazo-test".to_string(),
            image: crate::compose::OFFICIAL_SERVER_IMAGE.to_string(),
            token: "test-token".to_string(),
            host: "127.0.0.1".to_string(),
            port: 7092,
            auto_update_interval_ms: 0,
            auto_update_disabled_reason: None,
        }
    }

    fn ok(stdout: &str) -> CommandResult {
        CommandResult {
            ok: true,
            exit_code: Some(0),
            stdout: stdout.to_string(),
            output: stdout.to_string(),
        }
    }

    fn fail() -> CommandResult {
        CommandResult {
            ok: false,
            exit_code: Some(1),
            stdout: String::new(),
            output: "boom".to_string(),
        }
    }

    /// Scripted docker answers: `ps` returns `ps_stdout`, supervisor exec
    /// returns the computer ref for each id in `exec_tags` order (single
    /// values repeat), image inspect returns `inspect_stdout`, and every
    /// other command succeeds with empty output.
    fn scripted(ps_stdout: String, exec_tags: Vec<String>, inspect_ok: bool) -> Handler {
        Arc::new(move |command, args, _env| {
            if command != "docker" {
                return ok("");
            }
            if args.first().map(String::as_str) == Some("ps") {
                return ok(&ps_stdout);
            }
            if args.first().map(String::as_str) == Some("exec") {
                let tag = exec_tags.first().cloned().unwrap_or_default();
                return ok(&format!("{OFFICIAL_COMPUTER_IMAGE}:{tag}\n"));
            }
            if args.first().map(String::as_str) == Some("image")
                && args.get(1).map(String::as_str) == Some("inspect")
            {
                return if inspect_ok { ok(SHA) } else { fail() };
            }
            ok("")
        })
    }

    fn runner(handler: Handler) -> SharedRunner {
        Arc::new(FakeRunner::new(handler))
    }

    #[tokio::test]
    async fn manual_computer_unmanaged_returns_none() {
        let cfg = config(&["api", "worker", "web"]);
        let state = read_manual_computer(&cfg, "", "v2", &runner(scripted(String::new(), vec![], true)))
            .await
            .unwrap();
        assert!(state.is_none());
    }

    #[tokio::test]
    async fn manual_computer_uniform_and_current() {
        let cfg = config(&["api", "computer", "supervisor"]);
        let env = "RAKAZO_COMPUTER_IMAGE_TAG=v1\n";
        let state = read_manual_computer(
            &cfg,
            env,
            "v1",
            &runner(scripted(
                "abc123abc123\n".to_string(),
                vec!["v1".to_string()],
                true,
            )),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(state.uniform);
        assert!(state.current);
        assert_eq!(state.tags.from_tag, "v1");
        assert_eq!(state.tags.restore_tag, "v1");
        assert!(state.tags.source_available);
    }

    #[tokio::test]
    async fn manual_computer_stale_tag_is_uniform_but_not_current() {
        let cfg = config(&["api", "computer", "supervisor"]);
        let state = read_manual_computer(
            &cfg,
            "",
            "v2",
            &runner(scripted(
                "abc123abc123\n".to_string(),
                vec!["v1".to_string()],
                true,
            )),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(state.uniform, "cached uniform source stays recovery-eligible");
        assert!(!state.current);
        assert_eq!(state.tags.from_tag, "v1");
        assert_eq!(state.tags.to_tag, "v2");
        assert_eq!(state.env_tag, "latest");
    }

    #[tokio::test]
    async fn manual_computer_uninspectable_source_is_not_uniform() {
        let cfg = config(&["api", "computer", "supervisor"]);
        let state = read_manual_computer(
            &cfg,
            "",
            "v1",
            &runner(scripted(
                "abc123abc123\n".to_string(),
                vec!["v1".to_string()],
                false,
            )),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!state.uniform);
        assert!(!state.current);
        assert!(!state.tags.source_available);
    }

    #[tokio::test]
    async fn manual_computer_no_supervisor_running_uses_env_tag_not_current() {
        let cfg = config(&["api", "computer", "supervisor"]);
        let env = "RAKAZO_COMPUTER_IMAGE_TAG=v9\n";
        let state = read_manual_computer(
            &cfg,
            env,
            "v9",
            &runner(scripted(String::new(), vec![], true)),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!state.uniform, "empty fleet is never uniform/current");
        assert!(!state.current);
        assert_eq!(state.tags.from_tag, "v9");
    }

    #[tokio::test]
    async fn manual_computer_requires_supervisor_service() {
        let cfg = config(&["api", "computer"]);
        let error = read_manual_computer(
            &cfg,
            "",
            "v1",
            &runner(scripted(
                "abc123abc123\n".to_string(),
                vec!["v1".to_string()],
                true,
            )),
        )
        .await
        .unwrap_err();
        assert!(error.message().contains("RAKAZO_UPDATE_SERVICES"), "{error:?}");
    }

    #[tokio::test]
    async fn rollback_computer_requires_cached_previous_pin() {
        let cfg = config(&["api", "computer", "supervisor"]);
        // No previous pin in env.
        let error = read_rollback_computer(&cfg, "", &runner(scripted(String::new(), vec![], true)))
            .await
            .unwrap_err();
        assert!(error.message().contains("valid previous computer image pin"), "{error:?}");
        // Previous pin present but image not cached locally.
        let env = "RAKAZO_COMPUTER_IMAGE_TAG_PREVIOUS=v0\n";
        let error = read_rollback_computer(
            &cfg,
            env,
            &runner(scripted("abc123abc123\n".to_string(), vec!["v1".to_string()], false)),
        )
        .await
        .unwrap_err();
        assert!(error.message().contains("not cached locally"), "{error:?}");
        // Cached: rollback tags target the previous tag.
        let tags = read_rollback_computer(
            &cfg,
            env,
            &runner(scripted("abc123abc123\n".to_string(), vec!["v1".to_string()], true)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(tags.to_tag, "v0");
        assert_eq!(tags.from_tag, "v1");
    }

    #[tokio::test]
    async fn cache_computer_image_tags_the_cached_source() {
        let cfg = config(&["api", "computer", "supervisor"]);
        let (runner, fake) = {
            let fake = Arc::new(FakeRunner::new(scripted(String::new(), vec![], true)));
            let shared: SharedRunner = fake.clone();
            (shared, fake)
        };
        let cached = cache_computer_image(&cfg, "", "v1", &runner).await.unwrap();
        assert!(
            cached.starts_with("cached-") && cached.ends_with(&"a".repeat(64)),
            "{cached}"
        );
        let calls = fake.recorded_args();
        assert!(
            calls.iter().any(|args| args.get(1).map(String::as_str) == Some("tag")
                && args.iter().any(|a| a == SHA)
                && args.iter().any(|a| a.contains(&cached))),
            "{calls:?}"
        );
    }

    fn scheduled_handler(ps: BTreeMap<String, String>, inspect_image: &'static str) -> Handler {
        Arc::new(move |command, args, _env| {
            if command != "docker" {
                return ok("");
            }
            match args.first().map(String::as_str) {
                Some("ps") => {
                    let service = args
                        .iter()
                        .find_map(|a| a.strip_prefix("label=com.docker.compose.service="))
                        .unwrap_or("");
                    ok(ps.get(service).map(String::as_str).unwrap_or(""))
                }
                Some("exec") => ok("1111111111111111111111111111111111111111\n"),
                Some("inspect") => ok(inspect_image),
                Some("image") if args.get(1).map(String::as_str) == Some("inspect") => {
                    ok(inspect_image)
                }
                _ => ok(""),
            }
        })
    }

    fn releases() -> Vec<RemoteRelease> {
        vec![
            RemoteRelease {
                tag: "v1.0.0".to_string(),
                commit: "1111111111111111111111111111111111111111".to_string(),
            },
            RemoteRelease {
                tag: "v1.1.0".to_string(),
                commit: "2222222222222222222222222222222222222222".to_string(),
            },
        ]
    }

    #[tokio::test]
    async fn scheduled_runtime_uniform_baseline() {
        let cfg = config(&["api", "worker", "web"]);
        let mut ps = BTreeMap::new();
        ps.insert("api".to_string(), "aaaa1111aaaa\n".to_string());
        ps.insert("worker".to_string(), "bbbb2222bbbb\n".to_string());
        ps.insert("web".to_string(), "cccc3333cccc\n".to_string());
        let runner = runner(scheduled_handler(ps, SHA));
        let state = read_scheduled_runtime(&cfg, &releases(), &runner).await.unwrap();
        assert!(state.uniform);
        assert_eq!(
            state.baseline.tag,
            "sha-1111111111111111111111111111111111111111"
        );
        assert_eq!(state.services.len(), 3);
        // Baseline image is the published cached one: no pull needed.
        cache_runtime_baseline(&cfg, &state, &runner).await.unwrap();
    }

    #[tokio::test]
    async fn scheduled_runtime_missing_api_refuses() {
        let cfg = config(&["api", "worker", "web"]);
        let runner = runner(scheduled_handler(BTreeMap::new(), SHA));
        let error = read_scheduled_runtime(&cfg, &releases(), &runner)
            .await
            .unwrap_err();
        assert!(error.message().contains("running API"), "{error:?}");
    }

    #[tokio::test]
    async fn scheduled_runtime_mixed_images_not_uniform() {
        let cfg = config(&["api", "worker"]);
        let mut ps = BTreeMap::new();
        ps.insert("api".to_string(), "aaaa1111aaaa\n".to_string());
        ps.insert("worker".to_string(), "bbbb2222bbbb\n".to_string());
        // Worker container reports the other service's image id via the
        // shared handler only when inspecting the api container; simpler:
        // every inspect returns SHA_B here, so the baseline image differs
        // from the first service only if ids differ — they do not. Use a
        // per-container handler instead.
        let handler: Handler = Arc::new(move |command, args, _env| {
            if command != "docker" {
                return ok("");
            }
            match args.first().map(String::as_str) {
                Some("ps") => {
                    let service = args
                        .iter()
                        .find_map(|a| a.strip_prefix("label=com.docker.compose.service="))
                        .unwrap_or("");
                    ok(ps.get(service).map(String::as_str).unwrap_or(""))
                }
                Some("exec") => ok("1111111111111111111111111111111111111111\n"),
                Some("inspect") => {
                    if args.iter().any(|a| a == "aaaa1111aaaa") {
                        ok(SHA)
                    } else {
                        ok(SHA_B)
                    }
                }
                _ => ok(""),
            }
        });
        let runner = runner(handler);
        let state = read_scheduled_runtime(&cfg, &releases(), &runner).await.unwrap();
        assert!(!state.uniform, "mixed image ids are not a uniform baseline");
    }
}
