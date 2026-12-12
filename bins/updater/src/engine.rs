//! TS source: ~/projects/rakazo/infra/updater/src/index.ts
//! (`createUpdaterApp` orchestration: `/state`, `/plan`, `/apply`,
//! `/rollback`, `execute`, checkout reading, remote resolution) and
//! infra/updater/src/schedule.ts (`applyStableUpdate` aggregation).
//!
//! State machine over the deploy directory:
//!
//! - idle → planning (single-flight; a second plan is refused) → idle
//! - idle → applying (run lock shared by sync apply, async apply and
//!   rollback; a second mutation is refused) → idle, remembering the last
//!   run so Settings can confirm an apply after the API proxy drops
//! - a successful apply/rollback pins the new tag in `.env` (reverting the
//!   pin when a step fails) and flips the `current` release symlink.
//!
//! Runtime-state verification (`runtime_state` module, TS
//! runtime-state.ts) gates every path: manual plan/apply verify the
//! supervisor's computer image, rollback requires the previous computer
//! image cached, and scheduled applies verify the running fleet against
//! published releases. Image pruning remains deferred.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::compose::{
    ComposeTarget, ComposeUpdatePlanInput, ComposeUpdateStep, IMAGE_TAG_ENV,
    PREVIOUS_IMAGE_TAG_ENV, RemoteRelease, RollbackDecision, UpdateStrategy, commit_image_tag,
    compose_update_plan, fork_image_tag, git_index_content_diff_argv, git_status_argv,
    git_untracked_files_argv, git_worktree_content_diff_argv, parse_git_name_only,
    parse_ls_remote_releases, resolve_tracked_dirty_paths, restore_checkout_argv, rollback_target,
    select_latest_release,
};
use crate::config::{
    COMPUTER_TAG_ENV, PREVIOUS_COMPUTER_TAG_ENV, ServerUpdateRun, ServerUpdateStep, UpdaterConfig,
    now_iso, up_to_date_record,
};
use crate::envfile::{
    missing_secret_assignments_random, random_hex, read_tag_state, upsert_env_assignments,
};
use crate::errors::UpdaterError;
use crate::releases::ReleaseStore;
use crate::runner::{RunOptions, SharedRunner};
use crate::runtime_state::ComputerTagChange;
use crate::validation::{
    DEFAULT_UPDATE_REMOTE, OFFICIAL_REPO_URL, UpdateChannel, UpdateRequest, is_git_commit,
    parse_git_status_porcelain,
};

const STEP_TIMEOUTS_MS: &[(&str, u64)] = &[
    ("remote", 30_000),
    ("fetch", 180_000),
    ("checkout", 60_000),
    ("merge", 60_000),
    ("pull", 600_000),
    // A recreate can build, wait up to the worker's 50-minute
    // stop_grace_period for its running jobs, and then wait for health.
    ("recreate", 5_400_000),
    ("recover", 5_400_000),
];
const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const FETCH_TIMEOUT_MS: u64 = 180_000;

fn step_timeout_ms(step_id: &str) -> u64 {
    STEP_TIMEOUTS_MS
        .iter()
        .find(|(id, _)| *id == step_id)
        .map(|(_, ms)| *ms)
        .unwrap_or(DEFAULT_TIMEOUT_MS)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutInfo {
    pub present: bool,
    pub commit: Option<String>,
    pub branch: Option<String>,
    pub remote_url: Option<String>,
    pub dirty: bool,
    pub dirty_paths: Vec<String>,
}

impl CheckoutInfo {
    fn absent() -> Self {
        CheckoutInfo {
            present: false,
            commit: None,
            branch: None,
            remote_url: None,
            dirty: false,
            dirty_paths: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub main_channel: bool,
    pub async_apply: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StateResponse {
    pub deploy_dir: String,
    pub compose_files: Vec<String>,
    pub image: String,
    pub image_ref: String,
    pub running: bool,
    pub last_run: Option<ServerUpdateRun>,
    pub capabilities: Capabilities,
    pub auto_update_interval_hours: f64,
    pub auto_update_disabled_reason: Option<String>,
    pub current_tag: String,
    pub previous_tag: Option<String>,
    pub checkout: CheckoutInfo,
    /// Tag the `current` release symlink points at, when planted.
    pub current_release_link: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeFileStatus {
    pub path: String,
    pub exists: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanResponse {
    pub strategy: String,
    pub reason: String,
    pub current_tag: String,
    pub previous_tag: Option<String>,
    pub target_tag: Option<String>,
    pub target_commit: Option<String>,
    pub up_to_date: bool,
    pub checkout: CheckoutInfo,
    /// Diff of the configured Compose file list against the deploy dir.
    pub compose_file_diff: Vec<ComposeFileStatus>,
    pub current_release_link: Option<String>,
}

struct FlagGuard(Arc<AtomicBool>);

impl Drop for FlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub struct Engine {
    config: UpdaterConfig,
    runner: SharedRunner,
    releases: ReleaseStore,
    running: Arc<AtomicBool>,
    plan_in_flight: Arc<AtomicBool>,
    last_run: Mutex<Option<ServerUpdateRun>>,
    active: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Engine {
    pub fn new(config: UpdaterConfig, runner: SharedRunner) -> Self {
        let releases = ReleaseStore::new(config.deploy_dir.clone());
        Engine {
            config,
            runner,
            releases,
            running: Arc::new(AtomicBool::new(false)),
            plan_in_flight: Arc::new(AtomicBool::new(false)),
            last_run: Mutex::new(None),
            active: Mutex::new(None),
        }
    }

    pub fn config(&self) -> &UpdaterConfig {
        &self.config
    }

    fn acquire_running(&self) -> Result<FlagGuard, UpdaterError> {
        self.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| FlagGuard(Arc::clone(&self.running)))
            .map_err(|_| UpdaterError::refused("An update is already running."))
    }

    fn remember(&self, record: ServerUpdateRun) -> ServerUpdateRun {
        *self.last_run.lock().expect("last_run lock") = Some(record.clone());
        record
    }

    pub async fn wait_for_active_run(&self) {
        let handle = self.active.lock().expect("active lock").take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }

    async fn read_env_file(&self) -> Result<String, UpdaterError> {
        tokio::fs::read_to_string(&self.config.env_file)
            .await
            .map_err(|error| {
                UpdaterError::refused(format!(
                    "Could not read the deployment environment file at {}: {error}",
                    self.config.env_file.display()
                ))
            })
    }

    /// Atomic `.env` rewrite: sibling temp file (0600), fsync, rename over a
    /// regular non-symlink file. Ownership preservation from the TS writer
    /// is approximated by process ownership (same-user deployments).
    async fn write_env_assignments(
        &self,
        assignments: &BTreeMap<String, String>,
    ) -> Result<(), UpdaterError> {
        use tokio::io::AsyncWriteExt;
        let current = self.read_env_file().await?;
        let metadata = tokio::fs::symlink_metadata(&self.config.env_file).await?;
        let file_type = metadata.file_type();
        if !file_type.is_file() || file_type.is_symlink() {
            return Err(UpdaterError::refused(
                "The deployment environment must be a regular, non-symlink file.",
            ));
        }
        let contents = upsert_env_assignments(&current, assignments)?;
        let temporary = self
            .config
            .deploy_dir
            .join(format!(".env.rakazo-update-{}", random_hex(16)));
        let outcome: Result<(), UpdaterError> = async {
            let mut options = tokio::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.open(&temporary).await?;
            file.write_all(contents.as_bytes()).await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&temporary, &self.config.env_file).await?;
            Ok(())
        }
        .await;
        if outcome.is_err() {
            let _ = tokio::fs::remove_file(&temporary).await;
        }
        outcome
    }

    async fn git(&self, args: &[String], step_id: &str) -> crate::runner::CommandResult {
        self.runner
            .run(
                "git",
                args,
                &RunOptions {
                    cwd: self.config.deploy_dir.clone(),
                    timeout_ms: step_timeout_ms(step_id),
                    env: None,
                },
            )
            .await
    }

    fn compose_target(&self) -> ComposeTarget {
        ComposeTarget {
            compose_files: self
                .config
                .compose_files
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
            env_files: vec![self.config.env_file.to_string_lossy().into_owned()],
            project_name: self.config.project_name.clone(),
            services: self.config.update_services.clone(),
        }
    }

    async fn read_checkout(&self) -> CheckoutInfo {
        if !self.config.deploy_dir.join(".git").exists() {
            return CheckoutInfo::absent();
        }
        let argv = |parts: &[&str]| {
            parts
                .iter()
                .map(|part| part.to_string())
                .collect::<Vec<_>>()
        };
        let head = self.git(&argv(&["rev-parse", "HEAD"]), "read").await;
        let branch = self
            .git(&argv(&["rev-parse", "--abbrev-ref", "HEAD"]), "read")
            .await;
        let remote = self
            .git(&argv(&["remote", "get-url", DEFAULT_UPDATE_REMOTE]), "read")
            .await;
        let status = self.git(&git_status_argv(), "read").await;
        let untracked = self.git(&git_untracked_files_argv(), "read").await;

        let porcelain = parse_git_status_porcelain(if status.ok { &status.stdout } else { "" });
        let mut content_changed: Vec<String> = Vec::new();
        let mut content_diff_ok = true;
        if status.ok && !porcelain.clean {
            let worktree = self.git(&git_worktree_content_diff_argv(), "read").await;
            let index = self.git(&git_index_content_diff_argv(), "read").await;
            content_diff_ok = worktree.ok && index.ok;
            content_changed.extend(parse_git_name_only(if worktree.ok {
                &worktree.stdout
            } else {
                ""
            }));
            content_changed.extend(parse_git_name_only(if index.ok {
                &index.stdout
            } else {
                ""
            }));
        }
        let tracked = resolve_tracked_dirty_paths(
            &porcelain.changed,
            &content_changed,
            content_diff_ok,
            &parse_git_name_only(if untracked.ok { &untracked.stdout } else { "" }),
        );
        let state_readable = status.ok && untracked.ok;
        CheckoutInfo {
            present: true,
            commit: head.ok.then(|| head.stdout.trim().to_string()),
            branch: branch.ok.then(|| branch.stdout.trim().to_string()),
            remote_url: remote.ok.then(|| remote.stdout.trim().to_string()),
            dirty: if state_readable { tracked.dirty } else { true },
            dirty_paths: if state_readable {
                tracked.dirty_paths
            } else {
                vec!["(the updater could not verify the checkout state)".to_string()]
            },
        }
    }

    /// `ls-remote` reads without cloning, so a plan never mutates the
    /// checkout. The exact ref must match its own row: `ls-remote` patterns
    /// also match `feature/main` for `main`.
    async fn resolve_remote_head(&self, request: &UpdateRequest) -> Result<String, UpdaterError> {
        let reference = format!("refs/heads/{}", request.branch);
        let listed = self
            .runner
            .run(
                "git",
                &[
                    "ls-remote".to_string(),
                    "--heads".to_string(),
                    "--".to_string(),
                    request.repo_url.clone(),
                    reference.clone(),
                ],
                &RunOptions {
                    cwd: self.config.deploy_dir.clone(),
                    timeout_ms: FETCH_TIMEOUT_MS,
                    env: None,
                },
            )
            .await;
        if !listed.ok {
            return Err(UpdaterError::refused(format!(
                "Could not read {} from {}.",
                request.branch, request.repo_url
            )));
        }
        let commit = listed
            .stdout
            .lines()
            .find(|entry| entry.split_whitespace().nth(1) == Some(reference.as_str()))
            .and_then(|entry| entry.split_whitespace().next())
            .unwrap_or("")
            .to_string();
        if !is_git_commit(&commit) {
            return Err(UpdaterError::refused(format!(
                "{} has no branch called {}.",
                request.repo_url, request.branch
            )));
        }
        Ok(commit)
    }

    async fn resolve_release(
        &self,
        repo_url: &str,
    ) -> Result<(String, String, String), UpdaterError> {
        let (_releases, tag, commit, image_tag) = self.resolve_release_full(repo_url).await?;
        Ok((tag, commit, image_tag))
    }

    /// Like `resolve_release`, but also returns the full published
    /// release list the scheduled runtime verification matches against.
    async fn resolve_release_full(
        &self,
        repo_url: &str,
    ) -> Result<(Vec<RemoteRelease>, String, String, String), UpdaterError> {
        let listed = self
            .runner
            .run(
                "git",
                &[
                    "ls-remote".to_string(),
                    "--tags".to_string(),
                    "--".to_string(),
                    repo_url.to_string(),
                ],
                &RunOptions {
                    cwd: self.config.deploy_dir.clone(),
                    timeout_ms: FETCH_TIMEOUT_MS,
                    env: None,
                },
            )
            .await;
        if !listed.ok {
            return Err(UpdaterError::refused(format!(
                "Could not read releases from {repo_url}: {}",
                listed.output
            )));
        }
        let releases = parse_ls_remote_releases(&listed.stdout);
        let Some(release) = select_latest_release(&releases) else {
            return Err(UpdaterError::refused(format!(
                "{repo_url} has no published release tags, so there is no image to pull."
            )));
        };
        let image_tag = commit_image_tag(&release.commit)?;
        Ok((releases, release.tag, release.commit, image_tag))
    }

    pub async fn state(&self) -> Result<StateResponse, UpdaterError> {
        let env_contents = self.read_env_file().await?;
        let tags = read_tag_state(&env_contents);
        let checkout = self.read_checkout().await;
        let image_reference = crate::config::config_image_ref(&self.config, &tags.current_tag)?;
        Ok(StateResponse {
            deploy_dir: self.config.deploy_dir.to_string_lossy().into_owned(),
            compose_files: self
                .config
                .compose_files
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
            image: self.config.image.clone(),
            image_ref: image_reference,
            running: self.running.load(Ordering::SeqCst),
            last_run: self.last_run.lock().expect("last_run lock").clone(),
            capabilities: Capabilities {
                main_channel: true,
                async_apply: true,
            },
            auto_update_interval_hours: self.config.auto_update_interval_ms as f64 / 3_600_000.0,
            auto_update_disabled_reason: self.config.auto_update_disabled_reason.clone(),
            current_tag: tags.current_tag,
            previous_tag: tags.previous_tag,
            checkout,
            current_release_link: self.releases.current_tag(),
        })
    }

    /// Single-flight plan: computes the target and the Compose-file diff
    /// without mutating the deployment.
    pub async fn plan(&self, request: UpdateRequest) -> Result<PlanResponse, UpdaterError> {
        if self
            .plan_in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(UpdaterError::refused("A plan is already running."));
        }
        let _guard = FlagGuard(Arc::clone(&self.plan_in_flight));
        let env_contents = self.read_env_file().await?;
        let tags = read_tag_state(&env_contents);
        let decision = crate::compose::choose_update_strategy(request.official);
        let checkout = self.read_checkout().await;

        let (target_tag, target_commit, up_to_date, reason) = if decision.strategy
            == UpdateStrategy::Build
        {
            let commit = self.resolve_remote_head(&request).await?;
            let up_to_date =
                up_to_date_for_build(&tags.current_tag, checkout.commit.as_deref(), Some(&commit));
            (None, Some(commit), up_to_date, decision.reason.clone())
        } else if request.channel == UpdateChannel::Main {
            let commit = self.resolve_remote_head(&request).await?;
            let image_tag = commit_image_tag(&commit)?;
            let short: String = commit.chars().take(7).collect();
            let reason = format!(
                "{} Latest {} build: {}.",
                decision.reason, request.branch, short
            );
            // TS plan (index.ts): the main channel also requires the
            // supervisor's computer image to be current. The stable
            // preview below stays app-tag-only, as in TS.
            let computer_current = crate::runtime_state::read_manual_computer(
                &self.config,
                &env_contents,
                &image_tag,
                &self.runner,
            )
            .await?
            .map(|computer| computer.current)
            .unwrap_or(true);
            let up_to_date = image_tag == tags.current_tag && computer_current;
            (Some(image_tag), Some(commit), up_to_date, reason)
        } else {
            let (release_tag, commit, image_tag) = self.resolve_release(&request.repo_url).await?;
            let reason = format!(
                "{} Latest stable release: {}.",
                decision.reason, release_tag
            );
            let up_to_date = image_tag == tags.current_tag;
            (Some(image_tag), Some(commit), up_to_date, reason)
        };

        Ok(PlanResponse {
            strategy: decision.strategy.as_str().to_string(),
            reason,
            current_tag: tags.current_tag,
            previous_tag: tags.previous_tag,
            target_tag,
            target_commit,
            up_to_date,
            checkout,
            compose_file_diff: self
                .config
                .compose_files
                .iter()
                .map(|path| ComposeFileStatus {
                    path: path.to_string_lossy().into_owned(),
                    exists: path.exists(),
                })
                .collect(),
            current_release_link: self.releases.current_tag(),
        })
    }

    pub async fn apply_sync(
        self: &Arc<Self>,
        request: UpdateRequest,
    ) -> Result<ServerUpdateRun, UpdaterError> {
        let _guard = self.acquire_running()?;
        self.apply_manual(request).await
    }

    /// Starts the update in the background (202 semantics). The failure of a
    /// background run is remembered as its `lastRun`, matching TS.
    pub fn apply_async(self: &Arc<Self>, request: UpdateRequest) -> Result<(), UpdaterError> {
        let _guard = self.acquire_running()?;
        // Move the guard into the task so the lock clears when it finishes.
        let engine = Arc::clone(self);
        let job = tokio::spawn(async move {
            let _guard = _guard;
            if let Err(error) = engine.apply_manual(request.clone()).await {
                let message = error.message().to_string();
                tracing::error!(error = %message, "background update failed");
                let now = now_iso();
                engine.remember(ServerUpdateRun {
                    started_at: now.clone(),
                    finished_at: Some(now),
                    ok: false,
                    from_commit: None,
                    to_commit: None,
                    from_tag: None,
                    to_tag: None,
                    strategy: None,
                    repo_url: request.repo_url.clone(),
                    branch: request.branch.clone(),
                    restart: "not-required".to_string(),
                    restart_advice: message.clone(),
                    error: Some(message),
                    steps: Vec::new(),
                });
            }
        });
        *self.active.lock().expect("active lock") = Some(job);
        Ok(())
    }

    pub async fn rollback(self: &Arc<Self>) -> Result<ServerUpdateRun, UpdaterError> {
        let _guard = self.acquire_running()?;
        self.rollback_locked().await
    }

    /// In-process entry point for scheduled work (TS
    /// `applyScheduledUpdate` and the scheduled branch of `apply`).
    /// Scheduled checks cannot weaken their safeguards: the running
    /// fleet is verified against published releases (runtime-state.ts)
    /// before anything is touched, recovery requires a uniform
    /// baseline distinct from the target, and a verified no-op
    /// repairs drifted pins instead of recreating.
    pub async fn apply_scheduled(self: &Arc<Self>) -> Result<ServerUpdateRun, UpdaterError> {
        let _guard = self.acquire_running()?;
        if let Some(reason) = &self.config.auto_update_disabled_reason {
            return Err(UpdaterError::refused(reason.clone()));
        }
        if self.config.image != crate::compose::OFFICIAL_SERVER_IMAGE {
            return Err(UpdaterError::refused(
                "Scheduled updates require the official stable release image.",
            ));
        }
        let request = UpdateRequest {
            repo_url: OFFICIAL_REPO_URL.to_string(),
            branch: "main".to_string(),
            official: true,
            channel: UpdateChannel::Stable,
        };
        let env_contents = self.read_env_file().await?;
        let tags = read_tag_state(&env_contents);
        let checkout = self.read_checkout().await;
        let (releases, release_tag, target_commit, target_tag) =
            self.resolve_release_full(&request.repo_url).await?;
        let runtime =
            crate::runtime_state::read_scheduled_runtime(&self.config, &releases, &self.runner)
                .await?;
        let computer = crate::runtime_state::read_scheduled_computer(
            &self.config,
            &runtime,
            &env_contents,
            &target_tag,
            &self.runner,
        )
        .await?;
        crate::runtime_state::cache_runtime_baseline(&self.config, &runtime, &self.runner).await?;
        let recovery_allowed = runtime.uniform
            && runtime.baseline.tag != target_tag
            && computer
                .as_ref()
                .map(|c| c.uniform)
                .unwrap_or(true);
        let computer_tags = computer.as_ref().map(|c| c.tags.clone());
        let current = runtime.uniform
            && runtime
                .services
                .iter()
                .all(|s| s.commit == target_commit);
        if current && computer.as_ref().map(|c| c.current).unwrap_or(true) {
            // Verified no-op: repair drifted pins only (TS scheduled branch).
            let mut pins: BTreeMap<String, String> = BTreeMap::new();
            if tags.current_tag != target_tag {
                pins.insert(IMAGE_TAG_ENV.to_string(), target_tag.clone());
            }
            if let Some(computer) = &computer
                && computer.env_tag != target_tag
            {
                pins.insert(COMPUTER_TAG_ENV.to_string(), target_tag.clone());
            }
            if !pins.is_empty() {
                self.write_env_assignments(&pins).await?;
            }
            return Ok(self.remember(up_to_date_record(
                &request.repo_url,
                &request.branch,
                &target_tag,
                "pull",
                Some(target_commit),
            )));
        }
        // Recovery pins must describe the observed runtime, not a stale
        // environment file.
        let from_tag = runtime.baseline.tag.clone();
        let from_commit = Some(runtime.baseline.commit.clone());
        let steps = compose_update_plan(ComposeUpdatePlanInput {
            strategy: UpdateStrategy::Pull,
            target: self.compose_target(),
            repo_url: Some(request.repo_url.clone()),
            branch: Some(request.branch.clone()),
            repoint_remote: checkout.remote_url.is_none()
                || crate::validation::repo_identity(checkout.remote_url.as_deref().unwrap_or(""))
                    != crate::validation::repo_identity(&request.repo_url),
        })?;
        let cached_computer_tag = match &computer_tags {
            Some(tags) => {
                self.cache_computer_tags(&env_contents, tags, &from_tag, &target_tag)
                    .await?
            }
            None => None,
        };
        let record = self
            .execute(ExecuteInput {
                repo_url: request.repo_url.clone(),
                branch: request.branch.clone(),
                strategy: UpdateStrategy::Pull,
                recovery_allowed,
                from_tag,
                original_previous_tag: tags.previous_tag.clone(),
                to_tag: Some(target_tag),
                from_commit,
                from_branch: checkout.branch.clone(),
                to_commit: Some(target_commit),
                restore_remote_url: None,
                steps,
                restart_advice: format!(
                    "The updater deployed {release_tag} from its full source-commit image tag and recreated the API, worker, and web containers. Migrations ran inside the new API container before it became healthy."
                ),
                computer_tags,
                cached_computer_tag,
            })
            .await;
        Ok(self.remember(record))
    }

    /// Cache the source computer image for recovery unless TS would
    /// preserve computer history (unavailable source, or neither the app
    /// nor the computer tag changes). Returns the cache tag when taken.
    async fn cache_computer_tags(
        &self,
        env: &str,
        tags: &ComputerTagChange,
        from_tag: &str,
        to_tag: &str,
    ) -> Result<Option<String>, UpdaterError> {
        let preserve = !tags.source_available
            || (tags.from_tag == tags.to_tag && from_tag == to_tag);
        if preserve {
            return Ok(None);
        }
        Ok(Some(
            crate::runtime_state::cache_computer_image(
                &self.config,
                env,
                &tags.from_tag,
                &self.runner,
            )
            .await?,
        ))
    }

    fn flip_current_best_effort(&self, tag: &str) {
        if let Err(error) = self.releases.point_current(tag) {
            tracing::warn!(error = %error.message(), tag, "could not update the current-release symlink");
        }
    }

    async fn apply_manual(&self, request: UpdateRequest) -> Result<ServerUpdateRun, UpdaterError> {
        let decision = crate::compose::choose_update_strategy(request.official);
        let env_contents = self.read_env_file().await?;
        let tags = read_tag_state(&env_contents);
        let checkout = self.read_checkout().await;
        // Manual computer state (TS readManualComputer, below in the pull
        // branch): an unmanaged computer service keeps today's defaults.
        let mut computer_current = true;
        let mut recovery_allowed = true;
        let mut computer_tags: Option<ComputerTagChange> = None;

        if decision.strategy == UpdateStrategy::Build {
            if !checkout.present {
                return Err(UpdaterError::refused(
                    "Building a fork needs the deployment's git checkout, and RAKAZO_DEPLOY_DIR has no .git directory. Clone the fork to the deployment directory, or switch back to the official repository to use published images.",
                ));
            }
            if checkout.remote_url.is_none() {
                let remote = DEFAULT_UPDATE_REMOTE;
                return Err(UpdaterError::refused(format!(
                    "Building a fork needs the deployment checkout to have an {remote} remote. Add it or clone the fork again before updating."
                )));
            }
            if checkout.dirty {
                return Err(UpdaterError::refused(
                    "The deployment checkout has changed or untracked source files, or its state could not be verified. Commit, stash, clean, or fix it before updating.",
                ));
            }
            match &checkout.commit {
                Some(commit) if is_git_commit(commit) => {}
                _ => {
                    return Err(UpdaterError::refused(
                        "The deployment checkout's current commit could not be verified. Fix it before updating.",
                    ));
                }
            }
        }

        let mut target_tag: Option<String> = None;
        let mut target_commit: Option<String> = None;
        let mut release_tag: Option<String> = None;
        if decision.strategy == UpdateStrategy::Pull {
            if request.channel == UpdateChannel::Main {
                let commit = self.resolve_remote_head(&request).await?;
                target_tag = Some(commit_image_tag(&commit)?);
                target_commit = Some(commit);
            } else {
                let (tag, commit, image_tag) = self.resolve_release(&request.repo_url).await?;
                release_tag = Some(tag);
                target_tag = Some(image_tag);
                target_commit = Some(commit);
            }
            // Both pull channels verify the running computer image (TS
            // manual branch); inspection failure refuses before any
            // mutation, and a non-uniform source disables recovery.
            let target = target_tag.clone().expect("resolved above");
            let computer = crate::runtime_state::read_manual_computer(
                &self.config,
                &env_contents,
                &target,
                &self.runner,
            )
            .await?;
            if let Some(computer) = computer {
                computer_current = computer.current;
                recovery_allowed = computer.uniform;
                computer_tags = Some(computer.tags);
            }
            if target_tag.as_deref() == Some(tags.current_tag.as_str()) && computer_current {
                let tag = target_tag.clone().expect("set above");
                self.flip_current_best_effort(&tag);
                return Ok(self.remember(up_to_date_record(
                    &request.repo_url,
                    &request.branch,
                    &tag,
                    "pull",
                    target_commit,
                )));
            }
        } else {
            let remote_head = self.resolve_remote_head(&request).await?;
            if up_to_date_for_build(
                &tags.current_tag,
                checkout.commit.as_deref(),
                Some(&remote_head),
            ) {
                self.flip_current_best_effort(&tags.current_tag.clone());
                return Ok(self.remember(up_to_date_record(
                    &request.repo_url,
                    &request.branch,
                    &tags.current_tag.clone(),
                    "build",
                    checkout.commit.clone(),
                )));
            }
        }

        let steps = compose_update_plan(ComposeUpdatePlanInput {
            strategy: decision.strategy,
            target: self.compose_target(),
            repo_url: Some(request.repo_url.clone()),
            branch: Some(request.branch.clone()),
            repoint_remote: checkout.remote_url.is_none()
                || crate::validation::repo_identity(checkout.remote_url.as_deref().unwrap_or(""))
                    != crate::validation::repo_identity(&request.repo_url),
        })?;

        let restore_remote_url = if decision.strategy == UpdateStrategy::Build {
            match &checkout.remote_url {
                Some(remote)
                    if crate::validation::repo_identity(remote)
                        != crate::validation::repo_identity(&request.repo_url) =>
                {
                    Some(remote.clone())
                }
                _ => None,
            }
        } else {
            None
        };
        let restart_advice = if decision.strategy == UpdateStrategy::Pull {
            format!(
                "The updater deployed {} from its full source-commit image tag and recreated the API, worker, and web containers. Migrations ran inside the new API container before it became healthy.",
                release_tag.or(target_tag.clone()).unwrap_or_default()
            )
        } else {
            "The updater built the fork and recreated the API, worker, and web containers. Migrations ran inside the new API container before it started serving.".to_string()
        };

        let cached_computer_tag = match &computer_tags {
            Some(ct) if decision.strategy == UpdateStrategy::Pull => {
                let to_tag = ct.to_tag.clone();
                self.cache_computer_tags(&env_contents, ct, &tags.current_tag, &to_tag)
                    .await?
            }
            _ => None,
        };

        let record = self
            .execute(ExecuteInput {
                repo_url: request.repo_url.clone(),
                branch: request.branch.clone(),
                strategy: decision.strategy,
                recovery_allowed,
                from_tag: tags.current_tag.clone(),
                original_previous_tag: tags.previous_tag.clone(),
                to_tag: target_tag,
                from_commit: checkout.commit.clone(),
                from_branch: checkout.branch.clone(),
                to_commit: target_commit,
                restore_remote_url,
                steps,
                restart_advice,
                computer_tags,
                cached_computer_tag,
            })
            .await;
        Ok(self.remember(record))
    }

    async fn rollback_locked(&self) -> Result<ServerUpdateRun, UpdaterError> {
        let env_contents = self.read_env_file().await?;
        let tags = read_tag_state(&env_contents);
        // TS order: rollback computer verification precedes the tag
        // decision, and recovery is allowed only from a cached source.
        let computer_tags =
            crate::runtime_state::read_rollback_computer(&self.config, &env_contents, &self.runner)
                .await?;
        let decision = rollback_target(Some(&tags.current_tag), tags.previous_tag.as_deref());
        let target = match decision {
            RollbackDecision::Tag(tag) => tag,
            RollbackDecision::Error(message) => {
                return Err(UpdaterError::refused(message));
            }
        };
        let checkout = self.read_checkout().await;
        // Never re-pull a rollback tag: registry tags can move. Reuse the
        // exact image cached when it ran (the pull step is filtered out).
        let steps: Vec<ComposeUpdateStep> = compose_update_plan(ComposeUpdatePlanInput {
            strategy: UpdateStrategy::Pull,
            target: self.compose_target(),
            repo_url: None,
            branch: None,
            repoint_remote: false,
        })?
        .into_iter()
        .filter(|step| step.id != "pull")
        .collect();
        let cached_computer_tag = match &computer_tags {
            Some(ct) => {
                self.cache_computer_tags(
                    &env_contents,
                    ct,
                    &tags.current_tag.clone(),
                    &target.clone(),
                )
                .await?
            }
            None => None,
        };
        let record = self
            .execute(ExecuteInput {
                repo_url: String::new(),
                branch: String::new(),
                strategy: UpdateStrategy::Pull,
                recovery_allowed: computer_tags
                    .as_ref()
                    .map(|t| t.source_available)
                    .unwrap_or(true),
                from_tag: tags.current_tag.clone(),
                original_previous_tag: tags.previous_tag.clone(),
                to_tag: Some(target.clone()),
                from_commit: checkout.commit.clone(),
                from_branch: checkout.branch.clone(),
                to_commit: None,
                restore_remote_url: None,
                steps,
                restart_advice: format!(
                    "Rolled back to {target}. Database migrations are not reversed: if the newer version added a migration, roll forward again or restore a database backup."
                ),
                computer_tags,
                cached_computer_tag,
            })
            .await;
        Ok(self.remember(record))
    }

    /// Pins the tag, runs the plan, and un-pins it again if the run failed,
    /// so a failed update never leaves `.env` pointing at an image the host
    /// does not have. On success the `current` symlink flips to the new
    /// release.
    async fn execute(&self, input: ExecuteInput) -> ServerUpdateRun {
        let mut state = ExecuteState {
            engine: self,
            record: ServerUpdateRun {
                started_at: now_iso(),
                finished_at: None,
                ok: false,
                from_commit: input.from_commit.clone(),
                to_commit: input.to_commit.clone(),
                from_tag: Some(input.from_tag.clone()),
                to_tag: input.to_tag.clone(),
                strategy: Some(input.strategy.as_str().to_string()),
                repo_url: input.repo_url.clone(),
                branch: input.branch.clone(),
                restart: "not-required".to_string(),
                restart_advice: input.restart_advice.clone(),
                error: None,
                steps: Vec::new(),
            },
            checkout_needs_restore: false,
            from_tag: input.from_tag.clone(),
            original_previous_tag: input.original_previous_tag.clone(),
            from_commit: input.from_commit.clone(),
            from_branch: input.from_branch.clone(),
            restore_remote_url: input.restore_remote_url.clone(),
            recovery_allowed: input.recovery_allowed,
        };
        state.body(&input).await;
        state.finish().await;
        state.record
    }
}

/// A fork is current only when its checkout is on the remote head *and* that
/// build is deployed.
fn up_to_date_for_build(
    current_tag: &str,
    commit: Option<&str>,
    target_commit: Option<&str>,
) -> bool {
    let (Some(commit), Some(target)) = (commit, target_commit) else {
        return false;
    };
    if commit != target {
        return false;
    }
    fork_image_tag(commit)
        .map(|tag| tag == current_tag)
        .unwrap_or(false)
}

struct ExecuteInput {
    repo_url: String,
    branch: String,
    strategy: UpdateStrategy,
    recovery_allowed: bool,
    from_tag: String,
    original_previous_tag: Option<String>,
    to_tag: Option<String>,
    from_commit: Option<String>,
    from_branch: Option<String>,
    to_commit: Option<String>,
    restore_remote_url: Option<String>,
    steps: Vec<ComposeUpdateStep>,
    restart_advice: String,
    computer_tags: Option<ComputerTagChange>,
    cached_computer_tag: Option<String>,
}

struct ExecuteState<'a> {
    engine: &'a Engine,
    record: ServerUpdateRun,
    checkout_needs_restore: bool,
    from_tag: String,
    original_previous_tag: Option<String>,
    from_commit: Option<String>,
    from_branch: Option<String>,
    restore_remote_url: Option<String>,
    recovery_allowed: bool,
}

impl ExecuteState<'_> {
    async fn run_step(
        &mut self,
        step: &ComposeUpdateStep,
        env: Option<&BTreeMap<String, String>>,
        set_error: bool,
    ) -> bool {
        run_step(
            &self.engine.runner,
            &self.engine.config,
            &mut self.record,
            step,
            env,
            set_error,
        )
        .await
    }

    async fn restore_checkout(&mut self) -> bool {
        if !self.checkout_needs_restore {
            return true;
        }
        self.checkout_needs_restore = false;
        let Some(commit) = self.from_commit.clone() else {
            return false;
        };
        let Ok(args) = restore_checkout_argv(self.from_branch.as_deref(), &commit) else {
            return false;
        };
        let step = ComposeUpdateStep {
            id: "restore-checkout".to_string(),
            label: "Restore the previous checkout".to_string(),
            command: "git".to_string(),
            args,
        };
        self.run_step(&step, None, false).await
    }

    async fn body(&mut self, input: &ExecuteInput) {
        let git_steps: Vec<ComposeUpdateStep> = input
            .steps
            .iter()
            .filter(|step| step.command == "git")
            .cloned()
            .collect();
        let compose_steps: Vec<ComposeUpdateStep> = input
            .steps
            .iter()
            .filter(|step| step.command != "git")
            .cloned()
            .collect();

        for step in &git_steps {
            if step.id == "checkout" || step.id == "merge" {
                self.checkout_needs_restore = true;
            }
            if !self.run_step(step, None, true).await {
                return;
            }
        }

        // The build path only knows its tag after the fast-forward, because
        // the tag is the commit.
        let mut to_tag = input.to_tag.clone();
        if input.strategy == UpdateStrategy::Build {
            let head = self
                .engine
                .git(&["rev-parse".to_string(), "HEAD".to_string()], "read")
                .await;
            let commit = head.stdout.trim().to_string();
            if !head.ok || !is_git_commit(&commit) {
                self.record.error = Some("Could not read the commit to build.".to_string());
                return;
            }
            self.record.to_commit = Some(commit.clone());
            match fork_image_tag(&commit) {
                Ok(tag) => {
                    to_tag = Some(tag.clone());
                    self.record.to_tag = Some(tag);
                }
                Err(_) => {
                    self.record.error = Some("Could not read the commit to build.".to_string());
                    return;
                }
            }
        }
        let Some(to_tag) = to_tag else {
            self.record.error = Some("Could not resolve a target image tag.".to_string());
            return;
        };
        self.record.to_tag = Some(to_tag.clone());

        // Computer pin bookkeeping (TS execute): history is preserved
        // when the source was unavailable or neither tag changes;
        // otherwise the previous computer pin becomes the cache tag
        // taken before this run.
        let computer_tags = input.computer_tags.clone();
        let preserve_computer_history = computer_tags.as_ref().is_some_and(|tags| {
            !tags.source_available
                || (tags.from_tag == tags.to_tag
                    && input.to_tag.as_deref() == Some(self.from_tag.as_str()))
        });
        let cached_computer_tag = match &computer_tags {
            Some(tags) => input
                .cached_computer_tag
                .clone()
                .unwrap_or_else(|| tags.from_tag.clone()),
            None => String::new(),
        };
        let source_unavailable = computer_tags
            .as_ref()
            .is_some_and(|tags| !tags.source_available);
        let previous_pin = if self.from_tag == to_tag || source_unavailable {
            self.original_previous_tag
                .clone()
                .unwrap_or_else(|| self.from_tag.clone())
        } else {
            self.from_tag.clone()
        };
        let pin_result = async {
            let contents = self.engine.read_env_file().await?;
            let mut pins = missing_secret_assignments_random(&contents);
            pins.insert(IMAGE_TAG_ENV.to_string(), to_tag.clone());
            pins.insert(PREVIOUS_IMAGE_TAG_ENV.to_string(), previous_pin);
            if let Some(tags) = &computer_tags {
                pins.insert(COMPUTER_TAG_ENV.to_string(), tags.to_tag.clone());
                pins.insert(
                    PREVIOUS_COMPUTER_TAG_ENV.to_string(),
                    if preserve_computer_history {
                        tags.previous_tag.clone().unwrap_or_default()
                    } else {
                        cached_computer_tag.clone()
                    },
                );
            }
            self.engine.write_env_assignments(&pins).await
        }
        .await;
        if pin_result.is_err() {
            self.record.error = Some(
                "Could not persist the target image tag in the deployment environment.".to_string(),
            );
            self.record.restart_advice = format!(
                "{} Nothing was recreated.",
                self.record.error.clone().unwrap_or_default()
            );
            return;
        }

        let mut compose_env: BTreeMap<String, String> = BTreeMap::new();
        compose_env.insert(IMAGE_TAG_ENV.to_string(), to_tag.clone());
        if let Some(tags) = &computer_tags {
            compose_env.insert(COMPUTER_TAG_ENV.to_string(), tags.to_tag.clone());
        }
        if let Some(commit) = &self.record.to_commit {
            compose_env.insert("GIT_SHA".to_string(), commit.clone());
        }

        for step in &compose_steps {
            if !self.run_step(step, Some(&compose_env), true).await {
                let primary_error = self
                    .record
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("{} failed.", step.label));
                // The failed revision may have changed Compose or files it
                // references. The old image must be recreated from the old
                // checkout, using the same configured Compose target.
                let checkout_restored = self.restore_checkout().await;
                let mut revert: BTreeMap<String, String> = BTreeMap::new();
                revert.insert(IMAGE_TAG_ENV.to_string(), self.from_tag.clone());
                revert.insert(
                    PREVIOUS_IMAGE_TAG_ENV.to_string(),
                    self.original_previous_tag
                        .clone()
                        .unwrap_or_else(|| self.from_tag.clone()),
                );
                if let Some(tags) = &computer_tags {
                    revert.insert(COMPUTER_TAG_ENV.to_string(), tags.restore_tag.clone());
                    revert.insert(
                        PREVIOUS_COMPUTER_TAG_ENV.to_string(),
                        tags.previous_tag.clone().unwrap_or_default(),
                    );
                }
                let env_restored = self.engine.write_env_assignments(&revert).await.is_ok();
                if step.id == "recreate" && !self.recovery_allowed {
                    self.record.restart = "manual".to_string();
                    self.record.restart_advice = format!(
                        "{primary_error} Reconciliation failed without a distinct, uniform previous release to restore. The failed target was not retried as recovery. Manual intervention is required{}.",
                        if env_restored {
                            ""
                        } else {
                            "; environment pins also need repair"
                        }
                    );
                } else if step.id == "recreate" {
                    let previous = self.engine.compose_target();
                    let recovered = match previous.up_argv(false) {
                        Ok(invocation) => {
                            let step = ComposeUpdateStep {
                                id: "recover".to_string(),
                                label: format!(
                                    "Restore the previously running {} image",
                                    self.from_tag
                                ),
                                command: invocation.command,
                                args: invocation.args,
                            };
                            let mut env: BTreeMap<String, String> = BTreeMap::new();
                            env.insert(IMAGE_TAG_ENV.to_string(), self.from_tag.clone());
                            if computer_tags.is_some() {
                                env.insert(
                                    COMPUTER_TAG_ENV.to_string(),
                                    cached_computer_tag.clone(),
                                );
                            }
                            checkout_restored && self.run_step(&step, Some(&env), false).await
                        }
                        Err(_) => false,
                    };
                    self.record.restart = if recovered {
                        "not-required".to_string()
                    } else {
                        "manual".to_string()
                    };
                    self.record.restart_advice = if recovered {
                        format!(
                            "{primary_error} The updater restored the previously running {} image{}. Read the failed step output before retrying.",
                            self.from_tag,
                            if env_restored {
                                " and its environment pin"
                            } else {
                                ", but could not restore the environment pin"
                            }
                        )
                    } else {
                        format!(
                            "{primary_error} Automatic recovery to {} {}{}. The runtime may contain a mix of versions; use the recorded commands to recover it manually.",
                            self.from_tag,
                            if checkout_restored {
                                "also failed"
                            } else {
                                "was skipped because the previous checkout could not be restored"
                            },
                            if env_restored {
                                ""
                            } else {
                                ", and the environment pin could not be restored"
                            }
                        )
                    };
                } else {
                    self.record.restart_advice = format!(
                        "{primary_error} No service was recreated{}. Read the failed step output before retrying.",
                        if env_restored {
                            ", and the prior environment pin was restored"
                        } else {
                            ", but the prior environment pin could not be restored"
                        }
                    );
                }
                self.record.error = Some(primary_error);
                return;
            }
        }

        self.record.ok = true;
        self.record.restart = "recreated".to_string();
        // Flip the current-release symlink to the deployed release. A failed
        // flip does not un-deploy anything (the .env pins already moved), so
        // it is reported in the advice instead of failing the run.
        if let Err(error) = self.engine.releases.point_current(&to_tag) {
            self.record.restart_advice.push_str(&format!(
                " Release link could not be updated: {}",
                error.message()
            ));
        }
        // TS best-effort image pruning (runtime-state.ts) is deferred here.
    }

    async fn finish(&mut self) {
        if !self.record.ok && self.checkout_needs_restore && !self.restore_checkout().await {
            self.record.restart_advice.push_str(
                " The previous checkout also could not be restored; fix it before retrying.",
            );
        }
        if !self.record.ok
            && let Some(remote_url) = self.restore_remote_url.clone()
        {
            let step = ComposeUpdateStep {
                id: "restore-remote".to_string(),
                label: format!("Restore the previous {DEFAULT_UPDATE_REMOTE} remote"),
                command: "git".to_string(),
                args: vec![
                    "remote".to_string(),
                    "set-url".to_string(),
                    DEFAULT_UPDATE_REMOTE.to_string(),
                    remote_url,
                ],
            };
            if !self.run_step(&step, None, false).await {
                self.record.restart_advice.push_str(
                    " The previous Git remote also could not be restored; fix it before retrying.",
                );
            }
        }
        self.record.finished_at = Some(now_iso());
    }
}

async fn run_step(
    runner: &SharedRunner,
    config: &UpdaterConfig,
    record: &mut ServerUpdateRun,
    step: &ComposeUpdateStep,
    env: Option<&BTreeMap<String, String>>,
    set_error: bool,
) -> bool {
    let effective_env = if step.command == "docker" {
        let mut merged: BTreeMap<String, String> = BTreeMap::new();
        merged.insert(
            "COMPOSE_PROJECT_NAME".to_string(),
            config.project_name.clone(),
        );
        if let Some(env) = env {
            merged.extend(env.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        Some(merged)
    } else {
        env.cloned()
    };
    let result = runner
        .run(
            &step.command,
            &step.args,
            &RunOptions {
                cwd: config.deploy_dir.clone(),
                timeout_ms: step_timeout_ms(&step.id),
                env: effective_env,
            },
        )
        .await;
    record.steps.push(ServerUpdateStep {
        id: step.id.clone(),
        label: step.label.clone(),
        ok: result.ok,
        exit_code: result.exit_code,
        output: result.output,
    });
    if !result.ok && set_error {
        record.error = Some(format!("{} failed.", step.label));
    }
    result.ok
}

/// Scheduled-check driver (schedule.ts `applyStableUpdate`): a run that
/// reports failure becomes an operator-facing error string with the failed
/// steps' diagnostics appended.
pub async fn apply_stable_update(engine: &Arc<Engine>) -> Result<(), String> {
    let result = engine
        .apply_scheduled()
        .await
        .map_err(|error| error.message().to_string())?;
    if !result.ok {
        let diagnostics = result
            .steps
            .iter()
            .filter(|step| !step.ok)
            .map(|step| format!("{}: {}", step.label, step.output))
            .collect::<Vec<_>>()
            .join("\n");
        let diagnostics = crate::envfile::truncate_output(&diagnostics);
        let parts = [
            result
                .error
                .clone()
                .unwrap_or_else(|| "Scheduled update failed.".to_string()),
            format!("Recovery status: {}.", result.restart),
            result.restart_advice.clone(),
            diagnostics,
        ];
        return Err(parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n"));
    }
    Ok(())
}
