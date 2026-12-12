//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/routes.ts
//! (computer create/resume/get/stop/delete/exec against Docker)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/computer-spec.ts
//! (`containerCreateOptions`: image, user, env, labels, binds, ports, limits)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/exec.ts
//! (`runContainerCommand` semantics: argv, cwd, env, timeout)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/screens.ts
//! (managedScreen/ensureManagedScreen, screen registry, idle screens)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/readiness.ts
//! (publishedScreenUrl, waitForScreenReady)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/computer-control.ts
//! (controlDesktop over the published/network control endpoint)
//!
//! Deferred with named TODOs (later waves): per-bot network creation and
//! reconnect (networks.ts) — including the isolated-mode screen-peer
//! rejoin in ensure/publishedScreenUrl, which needs the supervisor's own
//! container identity — resume drift matching for mounts/GPU/DNS/locale
//! (routes.ts resume block), volume-subpath homes, the browser-profile
//! checkpoint on stop, idle-screen close timers (screens.ts), and the
//! host-run supervisor user fallback (`hostComputerUser`): containers
//! here always run as 1000:1000.
//!
//! Wave 7 control surface: files list/read/write run through exec with the
//! TS python scripts (exec.ts / routes.ts), so they work against a real
//! container. The screen/browser paths (browser, observe, actions,
//! terminal, input, screen, screen-mode, screen release) run the ported
//! screens.ts desktop runtime (desktop.rs shell commands, screen_logic.rs
//! registry/action/observation logic, readiness polling and the
//! computer-control HTTP client below over raw tokio TCP — no new
//! dependency). Exec timeouts now report TS's exit 124 with the
//! `command timed out after N ms` note. File writes still pass content
//! base64-encoded as an argv entry instead of TS's exec stdin (the
//! browser helper does use exec stdin, via bollard's attached input),
//! which caps practical writes well below the 1 MiB request limit —
//! documented divergence.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{
    ContainerCreateBody, ContainerInspectResponse, ContainerSummary, DeviceRequest, HostConfig,
    Mount, PortBinding,
};
use bollard::query_parameters::RemoveContainerOptions;
use bollard::query_parameters::{CreateContainerOptionsBuilder, ListContainersOptionsBuilder};
// API_DEFAULT_VERSION re-exported at the crate root.
use bollard::API_DEFAULT_VERSION;
use bollard::Docker;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::backend::{
    ActionsOutcome, BackendError, BoxFuture, BrowserRequest, ComputerAction, ComputerBackend,
    ComputerIdentity, ComputerRecord, CreateComputerOutcome, CreateComputerRequest, ExecOutcome,
    ExecRequest, FileEntry, Observation, SandboxInput, normalize_workspace_relative, screen_key,
    workspace_target,
};
use crate::desktop::{
    DEFAULT_DESKTOP_ENV, DOCKER_DESKTOP_ENV, ScreenLayout, browser_profile_path_for_screen,
    ensure_screen_command, interactive_screen_command, reset_desktop_runtime_command, screen_ports,
    stop_extra_screen_command, terminal_command,
};
use crate::screen_logic::{
    ScreenSlot, apply_actions_argv, complete_released_screen, complete_warm_released_screen,
    computer_command_env, computer_control_timeout_ms, container_action_steps,
    container_network_name, control_handles_actions, next_screen_index, observe_command,
    oldest_idle_screen, page_browser_not_ready, parse_observation,
    published_loopback_control_host_port, refused_command, release_assigned_screen,
    resolve_computer_control_endpoint, resolve_screen_publish_target, screen_recently_ensured,
    screen_release_stop_command, screen_url_for, screen_url_with_token, xdotool_command,
};
use crate::spec::{
    COMPUTER_CACHE_ENV, COMPUTER_CONTROL_PORT, COMPUTER_USER, ComputerSpecConfig,
    MAX_DESKTOP_DISPLAY, SCREEN_VIEW_PORT, ScreenNetworkMode, container_name_for,
};

/// TS `MAX_COMPUTER_CONTROL_RESPONSE_BYTES` (computer-control.ts).
const MAX_CONTROL_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// TS `SCREEN_READY_TIMEOUT_MS` (readiness.ts).
const SCREEN_READY_TIMEOUT_MS: u64 = 45_000;
/// TS browser helper timeout (routes.ts `timeoutMs: 25_000`).
const PAGE_BROWSER_TIMEOUT_MS: u64 = 25_000;
/// TS default exec env (`runContainerCommand` in exec.ts).
const TS_DEFAULT_EXEC_ENV: [&str; 3] = [
    "DISPLAY=:1",
    "HOME=/home/rakazo",
    "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
];

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn nonempty_or<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    let trimmed = value.trim();
    if trimmed.is_empty() { fallback } else { value }
}

fn check_identity(
    record_bot: &str,
    record_space: &str,
    identity: &ComputerIdentity,
) -> Result<(), BackendError> {
    let (Some(bot_id), Some(space_id)) = (&identity.bot_id, &identity.space_id) else {
        return Err(BackendError::MissingIdentity);
    };
    if bot_id != record_bot || space_id != record_space {
        return Err(BackendError::IdentityMismatch);
    }
    Ok(())
}

fn map_docker_error(err: bollard::errors::Error) -> BackendError {
    match err {
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        } => BackendError::NotFound,
        other => BackendError::Other(other.to_string()),
    }
}

fn labels_of(summary: &ContainerSummary) -> (&str, &str) {
    let labels = summary.labels.as_ref();
    (
        labels
            .and_then(|l| l.get("rakazo.botId"))
            .map(String::as_str)
            .unwrap_or_default(),
        labels
            .and_then(|l| {
                l.get("rakazo.spaceId")
                    .or_else(|| l.get("rakazo.workspaceId"))
            })
            .map(String::as_str)
            .unwrap_or_default(),
    )
}

/// TS `computerScreens` + `computerScreenBoots` (screens.ts).
#[derive(Default)]
struct ScreenRegistry {
    screens: HashMap<String, HashMap<String, ScreenSlot>>,
    boots: HashMap<String, String>,
}

/// TS `controlDesktop` success (computer-control.ts).
struct ControlOutcome {
    completed: i64,
    observation: Option<Value>,
}

/// TS `attemptComputerControl` classification: `unavailable` when the
/// service was never reached (safe to replay), `failed` otherwise.
enum ControlFailure {
    // TS attemptComputerControl returns {status: "unavailable"} with no
    // error payload: the connect failure text is discarded there too.
    Unavailable,
    Failed(String),
}

/// TS `managedScreen`/`ensureManagedScreen` result (screens.ts).
struct ManagedScreen {
    info: ContainerInspectResponse,
    layout: ScreenLayout,
    screen_key: String,
    browser_profile: String,
    view_token: String,
    reused: bool,
}

/// Docker-backed computer operations via bollard over the daemon socket.
pub struct DockerBackend {
    docker: Docker,
    screen_network_mode: ScreenNetworkMode,
    screen_host: String,
    team_screen_limit: i64,
    control_via_loopback: bool,
    registry: Mutex<ScreenRegistry>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl DockerBackend {
    fn new(docker: Docker) -> Self {
        Self {
            docker,
            screen_network_mode: ScreenNetworkMode::Published,
            screen_host: "127.0.0.1".to_string(),
            team_screen_limit: MAX_DESKTOP_DISPLAY,
            control_via_loopback: false,
            registry: Mutex::new(ScreenRegistry::default()),
            locks: Mutex::new(HashMap::new()),
        }
    }

    /// Apply the supervisor's resolved screen settings (context.ts).
    pub fn with_screen_config(
        mut self,
        screen_network_mode: ScreenNetworkMode,
        screen_host: String,
        team_screen_limit: i64,
        control_via_loopback: bool,
    ) -> Self {
        self.screen_network_mode = screen_network_mode;
        self.screen_host = screen_host;
        self.team_screen_limit = team_screen_limit;
        self.control_via_loopback = control_via_loopback;
        self
    }

    /// Connect over the given unix socket path (or the default when None).
    pub fn connect(socket_path: Option<&str>) -> Result<Self, BackendError> {
        let docker = match socket_path {
            Some(path) => Docker::connect_with_unix(path, 120, API_DEFAULT_VERSION)
                .map_err(|e| BackendError::Other(format!("docker connect: {e}")))?,
            None => Docker::connect_with_unix_defaults()
                .map_err(|e| BackendError::Other(format!("docker connect: {e}")))?,
        };
        Ok(Self::new(docker))
    }

    /// Connect over a TCP Docker host (`DOCKER_HOST=tcp://…`).
    pub fn connect_http(host: &str) -> Result<Self, BackendError> {
        let docker = Docker::connect_with_http(host, 120, API_DEFAULT_VERSION)
            .map_err(|e| BackendError::Other(format!("docker connect: {e}")))?;
        Ok(Self::new(docker))
    }

    async fn inspect_full(&self, id: &str) -> Result<ContainerInspectResponse, BackendError> {
        self.docker
            .inspect_container(id, None)
            .await
            .map_err(map_docker_error)
    }

    fn record_from_info(
        id: &str,
        info: &ContainerInspectResponse,
    ) -> (ComputerRecord, HashMap<String, String>) {
        let labels: HashMap<String, String> = info
            .config
            .as_ref()
            .and_then(|c| c.labels.clone())
            .unwrap_or_default();
        let bot_id = labels.get("rakazo.botId").cloned().unwrap_or_default();
        let space_id = labels
            .get("rakazo.spaceId")
            .or_else(|| labels.get("rakazo.workspaceId"))
            .cloned()
            .unwrap_or_default();
        let image = info
            .config
            .as_ref()
            .and_then(|c| c.image.clone())
            .unwrap_or_default();
        let running = info.state.as_ref().and_then(|s| s.running).unwrap_or(false);
        (
            ComputerRecord {
                id: id.to_string(),
                bot_id,
                space_id,
                image,
                running,
            },
            labels,
        )
    }

    async fn inspect_record(
        &self,
        id: &str,
    ) -> Result<(ComputerRecord, HashMap<String, String>), BackendError> {
        let info = self.inspect_full(id).await?;
        Ok(Self::record_from_info(id, &info))
    }

    /// TS `managedContainer` (identity.ts): one inspect, managed-label
    /// check, then the bot/space identity gate.
    async fn managed_record_info(
        &self,
        id: &str,
        identity: &ComputerIdentity,
    ) -> Result<(ComputerRecord, ContainerInspectResponse), BackendError> {
        let info = self.inspect_full(id).await?;
        let (record, labels) = Self::record_from_info(id, &info);
        if labels.get("rakazo.managed").map(String::as_str) != Some("true") {
            return Err(BackendError::NotFound);
        }
        check_identity(&record.bot_id, &record.space_id, identity)?;
        Ok((record, info))
    }

    async fn find_by_name(&self, name: &str) -> Option<ComputerRecord> {
        let (record, labels) = self.inspect_record(name).await.ok()?;
        // Only our managed computers count (TS isRakazoContainer).
        if labels.get("rakazo.managed").map(String::as_str) == Some("true") {
            Some(record)
        } else {
            None
        }
    }

    /// Run one argv in a container and collect output (TS
    /// `runContainerCommand` in exec.ts, minus live streaming). `env`
    /// `None` selects the TS default exec env; `stdin` rides bollard's
    /// attached input (the page-browser helper); a timeout reports TS's
    /// exit 124 with the `command timed out after N ms` note
    /// (sandboxTimeoutCommand).
    async fn exec_in(
        &self,
        container_id: &str,
        argv: Vec<String>,
        env: Option<Vec<String>>,
        stdin: Option<Vec<u8>>,
        timeout_ms: Option<u64>,
        cwd: Option<String>,
    ) -> Result<ExecOutcome, BackendError> {
        let argv = if argv.is_empty() {
            vec!["/bin/echo".to_string(), "ready".to_string()]
        } else {
            argv
        };
        let env: Vec<String> =
            env.unwrap_or_else(|| TS_DEFAULT_EXEC_ENV.iter().map(|s| s.to_string()).collect());
        let exec_config = CreateExecOptions {
            cmd: Some(argv),
            attach_stdin: Some(stdin.is_some()),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            working_dir: Some(cwd.unwrap_or_else(|| "/home/rakazo".into())),
            env: Some(env),
            ..Default::default()
        };
        let created = self
            .docker
            .create_exec(container_id, exec_config)
            .await
            .map_err(map_docker_error)?;
        let timeout_ms = timeout_ms.unwrap_or(300_000);
        let timeout = Duration::from_millis(timeout_ms);
        let collect = async {
            let mut stdout = String::new();
            let mut stderr = String::new();
            match self
                .docker
                .start_exec(
                    &created.id,
                    Some(StartExecOptions {
                        detach: false,
                        tty: false,
                        ..Default::default()
                    }),
                )
                .await
            {
                Ok(StartExecResults::Attached { mut output, input }) => {
                    if let Some(data) = stdin {
                        // Write concurrently so a large stdin cannot
                        // deadlock against a full output pipe.
                        tokio::spawn(async move {
                            let mut input = input;
                            let _ = input.write_all(&data).await;
                            let _ = input.shutdown().await;
                        });
                    }
                    while let Some(item) = output.next().await {
                        match item {
                            Ok(LogOutput::StdOut { message }) => {
                                stdout.push_str(&String::from_utf8_lossy(&message));
                            }
                            Ok(LogOutput::StdErr { message }) => {
                                stderr.push_str(&String::from_utf8_lossy(&message));
                            }
                            Ok(_) => {}
                            Err(e) => {
                                stderr.push_str(&e.to_string());
                                break;
                            }
                        }
                    }
                }
                Ok(StartExecResults::Detached) => {}
                Err(e) => {
                    return ExecOutcome {
                        stdout,
                        stderr: format!("{stderr}{e}"),
                        code: 1,
                    };
                }
            }
            let code = match self.docker.inspect_exec(&created.id).await {
                Ok(info) => info.exit_code.unwrap_or(1) as i32,
                Err(_) => 1,
            };
            ExecOutcome {
                stdout,
                stderr,
                code,
            }
        };
        match tokio::time::timeout(timeout, collect).await {
            Ok(outcome) => Ok(outcome),
            Err(_) => Ok(ExecOutcome {
                stdout: String::new(),
                stderr: format!("command timed out after {timeout_ms} ms\n"),
                code: 124,
            }),
        }
    }

    /// The public exec/file path: request env pairs and cwd ride along
    /// (working dir defaults to the computer home, as before).
    async fn exec_argv(
        &self,
        container_id: &str,
        request: ExecRequest,
    ) -> Result<ExecOutcome, BackendError> {
        let env: Vec<String> = request
            .env
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        self.exec_in(
            container_id,
            request.argv.clone(),
            Some(env),
            None,
            request.timeout_ms,
            request.cwd.clone(),
        )
        .await
    }

    /// `bash -c <script>` with the TS default exec env (screens.ts calls).
    async fn bash_exec(
        &self,
        container_id: &str,
        script: &str,
    ) -> Result<ExecOutcome, BackendError> {
        self.exec_in(
            container_id,
            vec!["bash".to_string(), "-c".to_string(), script.to_string()],
            None,
            None,
            None,
            None,
        )
        .await
    }

    fn screen_lock_for(&self, computer_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .unwrap()
            .entry(computer_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// TS `currentComputerScreens`: a registry recorded under an earlier
    /// boot is cleared and reads as missing.
    fn current_screens_exist(&self, computer_id: &str, started_at: Option<&str>) -> bool {
        let mut registry = self.registry.lock().unwrap();
        let exists = registry.screens.contains_key(computer_id);
        if exists
            && let (Some(started), Some(recorded)) = (
                started_at,
                registry.boots.get(computer_id).map(String::as_str),
            )
            && recorded != started
        {
            registry.screens.remove(computer_id);
            registry.boots.remove(computer_id);
            return false;
        }
        exists
    }

    fn clear_screen_registry(&self, computer_id: &str) {
        let mut registry = self.registry.lock().unwrap();
        registry.screens.remove(computer_id);
        registry.boots.remove(computer_id);
    }

    fn set_screen_boot(&self, computer_id: &str, started_at: &str) {
        self.registry
            .lock()
            .unwrap()
            .boots
            .insert(computer_id.to_string(), started_at.to_string());
    }

    fn screen_boot(&self, computer_id: &str) -> Option<String> {
        self.registry
            .lock()
            .unwrap()
            .boots
            .get(computer_id)
            .cloned()
    }

    fn assigned_snapshot(&self, computer_id: &str) -> Option<HashMap<String, ScreenSlot>> {
        self.registry
            .lock()
            .unwrap()
            .screens
            .get(computer_id)
            .cloned()
    }

    fn store_assigned(&self, computer_id: &str, assigned: HashMap<String, ScreenSlot>) {
        self.registry
            .lock()
            .unwrap()
            .screens
            .insert(computer_id.to_string(), assigned);
    }

    fn slot_snapshot(&self, computer_id: &str, key: &str) -> Option<ScreenSlot> {
        self.registry
            .lock()
            .unwrap()
            .screens
            .get(computer_id)
            .and_then(|assigned| assigned.get(key).cloned())
    }

    fn update_slot(&self, computer_id: &str, key: &str, update: impl FnOnce(&mut ScreenSlot)) {
        let mut registry = self.registry.lock().unwrap();
        if let Some(slot) = registry
            .screens
            .get_mut(computer_id)
            .and_then(|assigned| assigned.get_mut(key))
        {
            update(slot);
        }
    }

    /// TS `teardownReleasedScreen`: run the stop script, then complete
    /// the release in the registry (warm-retaining the slot when asked).
    async fn teardown_released(
        &self,
        computer_id: &str,
        key: &str,
        index: i64,
        script: &str,
        retain_browser: bool,
    ) -> Result<(), BackendError> {
        let outcome = self.bash_exec(computer_id, script).await?;
        if outcome.code != 0 {
            return Err(BackendError::Other(
                nonempty_or(&outcome.stderr, "computer screen failed to stop").to_string(),
            ));
        }
        let mut assigned = self.assigned_snapshot(computer_id).unwrap_or_default();
        if retain_browser {
            complete_warm_released_screen(&mut assigned, key, index, now_ms());
            if let Some(slot) = assigned.get_mut(key) {
                slot.view_token = None;
            }
        } else {
            complete_released_screen(&mut assigned, key, index);
        }
        self.store_assigned(computer_id, assigned);
        Ok(())
    }

    fn stop_extra_script(&self, index: i64, key: &str) -> Result<String, BackendError> {
        stop_extra_screen_command(index, key, &DEFAULT_DESKTOP_ENV).map_err(BackendError::Other)
    }

    /// TS `setInteractiveScreen` (screens.ts): returns whether the slot's
    /// control state changed (the RAKAZO_CONTROL_RELEASED handshake).
    async fn set_interactive_screen(
        &self,
        container_id: &str,
        interactive: bool,
        control_token: Option<&str>,
        layout: &ScreenLayout,
    ) -> Result<bool, BackendError> {
        let script = interactive_screen_command(interactive, control_token, layout)
            .map_err(BackendError::Other)?;
        let outcome = self.bash_exec(container_id, &script).await?;
        if outcome.code != 0 {
            return Err(BackendError::Other(
                nonempty_or(&outcome.stderr, "control screen failed to start").to_string(),
            ));
        }
        Ok(interactive
            || control_token.is_none()
            || outcome.stdout.contains("RAKAZO_CONTROL_RELEASED\n"))
    }

    /// TS `ensureManagedScreenAttempt` (screens.ts). Caller holds the
    /// per-computer screen lock.
    async fn ensure_managed_screen_attempt(
        &self,
        computer_id: &str,
        identity: &ComputerIdentity,
        restore_control: bool,
    ) -> Result<ManagedScreen, BackendError> {
        let info = self.inspect_full(computer_id).await?;
        let started_at = info.state.as_ref().and_then(|s| s.started_at.clone());
        let mut assigned = if self.current_screens_exist(computer_id, started_at.as_deref()) {
            self.assigned_snapshot(computer_id).unwrap_or_default()
        } else {
            let reset_script =
                reset_desktop_runtime_command(&DEFAULT_DESKTOP_ENV).map_err(BackendError::Other)?;
            let reset = self.bash_exec(computer_id, &reset_script).await?;
            if reset.code != 0 {
                return Err(BackendError::Other(
                    nonempty_or(&reset.stderr, "computer screens failed to reset").to_string(),
                ));
            }
            if let Some(started) = &started_at {
                self.set_screen_boot(computer_id, started);
            }
            HashMap::new()
        };
        self.store_assigned(computer_id, assigned.clone());
        let key = screen_key(computer_id, identity);
        let lease = identity.screen_lease_id.as_deref();
        if !assigned.contains_key(&key) {
            let used: Vec<i64> = assigned.values().map(|slot| slot.index).collect();
            let has_free = (0..self.team_screen_limit).any(|i| !used.contains(&i));
            if !has_free
                && let Some(evicted_key) = oldest_idle_screen(&assigned, self.team_screen_limit)
                && let Some(evicted) = assigned.get(&evicted_key).cloned()
            {
                let evicted_index = release_assigned_screen(
                    &mut assigned,
                    &evicted_key,
                    evicted.lease_id.as_deref(),
                );
                self.store_assigned(computer_id, assigned.clone());
                if let Some(evicted_index) = evicted_index {
                    let script = self.stop_extra_script(evicted_index, &evicted_key)?;
                    self.teardown_released(
                        computer_id,
                        &evicted_key,
                        evicted_index,
                        &script,
                        false,
                    )
                    .await?;
                    assigned = self.assigned_snapshot(computer_id).unwrap_or_default();
                }
            }
        }
        // TS retryFailedScreenTeardown for this screen's slot.
        if assigned.get(&key).is_some_and(|slot| slot.releasing) {
            let slot = assigned.get(&key).expect("checked above").clone();
            if let Some(lease) = lease.filter(|lease| !lease.is_empty())
                && !crate::backend::can_take_screen_lease(slot.lease_id.as_deref(), Some(lease))
            {
                return Err(BackendError::LeaseConflict(
                    "This Team Computer screen is owned by a newer execution.".to_string(),
                ));
            }
            let script = self.stop_extra_script(slot.index, &key)?;
            self.teardown_released(computer_id, &key, slot.index, &script, false)
                .await?;
            assigned = self.assigned_snapshot(computer_id).unwrap_or_default();
        }
        let index = next_screen_index(&mut assigned, &key, lease, self.team_screen_limit)?;
        self.store_assigned(computer_id, assigned.clone());
        let layout = screen_ports(index, &DOCKER_DESKTOP_ENV).map_err(BackendError::Other)?;
        let view_token = {
            let mut assigned = self.assigned_snapshot(computer_id).unwrap_or_default();
            let slot = assigned.entry(key.clone()).or_default();
            if slot.view_token.is_none() {
                slot.view_token = Some(Uuid::new_v4().to_string());
            }
            let token = slot.view_token.clone().unwrap_or_default();
            self.store_assigned(computer_id, assigned);
            token
        };
        let ensure_script = ensure_screen_command(index, &key, &view_token, &DOCKER_DESKTOP_ENV)
            .map_err(BackendError::Other)?;
        let ensured = self.bash_exec(computer_id, &ensure_script).await?;
        if ensured.code != 0 {
            let log_script = format!(
                "tail -c 4000 /tmp/rakazo/screen-{}-browser.log 2>/dev/null || true",
                layout.display_number
            );
            let browser_log = self
                .bash_exec(computer_id, &log_script)
                .await
                .unwrap_or_default();
            {
                let mut assigned = self.assigned_snapshot(computer_id).unwrap_or_default();
                release_assigned_screen(&mut assigned, &key, None);
                self.store_assigned(computer_id, assigned);
            }
            let script = self.stop_extra_script(index, &key)?;
            self.teardown_released(computer_id, &key, index, &script, false)
                .await?;
            if self
                .assigned_snapshot(computer_id)
                .is_some_and(|assigned| assigned.is_empty())
            {
                self.clear_screen_registry(computer_id);
            }
            let detail = [ensured.stderr.trim(), browser_log.stdout.trim()]
                .iter()
                .filter(|part| !part.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string();
            return Err(BackendError::Other(if detail.is_empty() {
                format!("computer screen {} failed to start", layout.display)
            } else {
                detail
            }));
        }
        if restore_control
            && let Some(token) = self
                .slot_snapshot(computer_id, &key)
                .and_then(|slot| slot.control_token.clone())
        {
            self.set_interactive_screen(computer_id, true, Some(&token), &layout)
                .await?;
        }
        Ok(ManagedScreen {
            info,
            layout,
            browser_profile: browser_profile_path_for_screen(&key, &DOCKER_DESKTOP_ENV),
            screen_key: key,
            view_token,
            reused: false,
        })
    }

    /// TS `ensureManagedScreen` (screens.ts): retry across container
    /// restarts, confirming the boot marker only on a stable boot.
    /// Caller holds the per-computer screen lock. The network rejoin
    /// (networks.ts) is deferred with the per-bot network lifecycle.
    async fn ensure_managed_screen(
        &self,
        computer_id: &str,
        identity: &ComputerIdentity,
        restore_control: bool,
    ) -> Result<ManagedScreen, BackendError> {
        for _ in 0..3 {
            let screen = self
                .ensure_managed_screen_attempt(computer_id, identity, restore_control)
                .await?;
            let info = self.inspect_full(computer_id).await?;
            let before = screen
                .info
                .state
                .as_ref()
                .and_then(|s| s.started_at.clone());
            let after = info.state.as_ref().and_then(|s| s.started_at.clone());
            if before == after {
                if let Some(started) = &after {
                    self.set_screen_boot(computer_id, started);
                }
                let key = screen.screen_key.clone();
                self.update_slot(computer_id, &key, |slot| {
                    slot.ensured_at = Some(now_ms());
                });
                return Ok(ManagedScreen { info, ..screen });
            }
            self.clear_screen_registry(computer_id);
        }
        Err(BackendError::Other(
            "computer restarted during screen setup".to_string(),
        ))
    }

    /// TS `recentManagedScreen` (screens.ts). Caller holds the lock.
    async fn recent_managed_screen(
        &self,
        computer_id: &str,
        identity: &ComputerIdentity,
    ) -> Result<Option<ManagedScreen>, BackendError> {
        let info = self.inspect_full(computer_id).await?;
        let started_at = info.state.as_ref().and_then(|s| s.started_at.clone());
        if !self.current_screens_exist(computer_id, started_at.as_deref()) {
            return Ok(None);
        }
        let Some(started) = started_at else {
            return Ok(None);
        };
        if self.screen_boot(computer_id).as_deref() != Some(started.as_str()) {
            return Ok(None);
        }
        let key = screen_key(computer_id, identity);
        let Some(slot) = self.slot_snapshot(computer_id, &key) else {
            return Ok(None);
        };
        let Some(view_token) = slot.view_token.clone() else {
            return Ok(None);
        };
        if !screen_recently_ensured(Some(&slot), now_ms()) {
            return Ok(None);
        }
        let mut assigned = self.assigned_snapshot(computer_id).unwrap_or_default();
        let index = next_screen_index(
            &mut assigned,
            &key,
            identity.screen_lease_id.as_deref(),
            self.team_screen_limit,
        )?;
        self.store_assigned(computer_id, assigned);
        let layout = screen_ports(index, &DOCKER_DESKTOP_ENV).map_err(BackendError::Other)?;
        Ok(Some(ManagedScreen {
            info,
            layout,
            browser_profile: browser_profile_path_for_screen(&key, &DOCKER_DESKTOP_ENV),
            screen_key: key,
            view_token,
            reused: true,
        }))
    }

    /// TS `managedScreen` (screens.ts): identity check, per-computer
    /// lock, optional recent-screen reuse, then ensure.
    async fn managed_screen(
        &self,
        computer_id: &str,
        identity: &ComputerIdentity,
        restore_control: bool,
        reuse_recent: bool,
    ) -> Result<ManagedScreen, BackendError> {
        self.managed_record_info(computer_id, identity).await?;
        let lock = self.screen_lock_for(computer_id);
        let _guard = lock.lock().await;
        if reuse_recent
            && let Some(recent) = self.recent_managed_screen(computer_id, identity).await?
        {
            return Ok(recent);
        }
        self.ensure_managed_screen(computer_id, identity, restore_control)
            .await
    }

    fn networks_ip_map(info: &ContainerInspectResponse) -> HashMap<String, String> {
        info.network_settings
            .as_ref()
            .and_then(|settings| settings.networks.as_ref())
            .map(|networks| {
                networks
                    .iter()
                    .filter_map(|(name, endpoint)| {
                        endpoint
                            .ip_address
                            .as_ref()
                            .filter(|ip| !ip.is_empty())
                            .map(|ip| (name.clone(), ip.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn container_network_name_of(info: &ContainerInspectResponse) -> Option<String> {
        let mode = info
            .host_config
            .as_ref()
            .and_then(|host_config| host_config.network_mode.as_deref());
        let joined: Vec<String> = info
            .network_settings
            .as_ref()
            .and_then(|settings| settings.networks.as_ref())
            .map(|networks| networks.keys().cloned().collect())
            .unwrap_or_default();
        container_network_name(mode, &joined)
    }

    fn host_port_for(info: &ContainerInspectResponse, container_port: &str) -> Option<String> {
        info.network_settings
            .as_ref()
            .and_then(|settings| settings.ports.as_ref())
            .and_then(|ports| ports.get(&format!("{container_port}/tcp")))
            .and_then(|bindings| bindings.as_ref())
            .and_then(|bindings| bindings.first())
            .and_then(|binding| binding.host_port.clone())
    }

    /// TS `computerControlEndpoint` (computer-control.ts).
    fn control_endpoint(&self, info: &ContainerInspectResponse) -> Option<(String, String)> {
        let token = info
            .config
            .as_ref()
            .and_then(|config| config.env.as_ref())
            .and_then(|env| {
                env.iter()
                    .find_map(|entry| entry.strip_prefix("RAKAZO_COMPUTER_CONTROL_TOKEN="))
                    .map(str::to_string)
            });
        let published = if self.control_via_loopback {
            let bindings = info
                .network_settings
                .as_ref()
                .and_then(|settings| settings.ports.as_ref())
                .and_then(|ports| ports.get(&format!("{COMPUTER_CONTROL_PORT}/tcp")))
                .and_then(|bindings| bindings.as_ref());
            published_loopback_control_host_port(bindings)
        } else {
            None
        };
        resolve_computer_control_endpoint(
            token.as_deref(),
            Self::container_network_name_of(info).as_deref(),
            &Self::networks_ip_map(info),
            published.as_deref(),
            self.control_via_loopback,
        )
    }

    /// TS `publishedScreenUrl` (readiness.ts). The isolated-mode
    /// screen-peer connect is deferred with networks.ts.
    async fn published_screen_url(
        &self,
        container_id: &str,
        initial_info: Option<ContainerInspectResponse>,
        container_port: &str,
    ) -> Result<String, BackendError> {
        for attempt in 0..30 {
            let info = if attempt == 0
                && let Some(info) = &initial_info
            {
                info.clone()
            } else {
                self.inspect_full(container_id).await?
            };
            let target = resolve_screen_publish_target(
                self.screen_network_mode,
                Self::container_network_name_of(&info).as_deref(),
                &Self::networks_ip_map(&info),
                Self::host_port_for(&info, container_port).as_deref(),
                container_port,
                &self.screen_host,
            );
            if let Some((host, port)) = target {
                if !Self::wait_for_screen_ready(&host, &port, SCREEN_READY_TIMEOUT_MS).await {
                    return Err(BackendError::Other(
                        "computer screen did not become ready in time".to_string(),
                    ));
                }
                return Ok(screen_url_for(&port, &host));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(BackendError::Other(
            "computer screen port was not published".to_string(),
        ))
    }

    /// TS `waitForScreenReady` (readiness.ts): poll /embed.html for 2xx.
    async fn wait_for_screen_ready(host: &str, port: &str, timeout_ms: u64) -> bool {
        let Ok(port) = port.parse::<u16>() else {
            return false;
        };
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let request = format!(
                "GET /embed.html HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
            );
            let ready = matches!(
                http_round_trip(
                    host,
                    port,
                    request.as_bytes(),
                    Duration::from_millis(1_500),
                    64 * 1024,
                )
                .await,
                Ok((status, _)) if (200..300).contains(&status)
            );
            if ready {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    /// TS `observeContainer` (exec.ts).
    async fn observe_exec(
        &self,
        container_id: &str,
        display: &str,
    ) -> Result<Observation, BackendError> {
        let outcome = self
            .exec_in(
                container_id,
                vec![
                    "bash".to_string(),
                    "-lc".to_string(),
                    observe_command(display),
                ],
                None,
                None,
                None,
                None,
            )
            .await?;
        if outcome.code != 0 {
            return Err(BackendError::Other(
                nonempty_or(&outcome.stderr, "screen capture failed").to_string(),
            ));
        }
        parse_observation(&outcome.stdout).map_err(BackendError::Other)
    }

    /// TS `applyContainerActions` (exec.ts).
    async fn apply_actions_exec(
        &self,
        container_id: &str,
        actions: &[ComputerAction],
        display: &str,
        browser_profile: &str,
    ) -> Result<(), BackendError> {
        let steps = container_action_steps(actions, display, Some(browser_profile))
            .map_err(BackendError::Other)?;
        let steps_json =
            serde_json::to_string(&steps).map_err(|e| BackendError::Other(e.to_string()))?;
        let outcome = self
            .exec_in(
                container_id,
                apply_actions_argv(&steps_json),
                None,
                None,
                None,
                None,
            )
            .await?;
        if outcome.code != 0 {
            return Err(BackendError::Other(
                nonempty_or(&outcome.stderr, "computer action failed").to_string(),
            ));
        }
        Ok(())
    }

    /// TS `runHelper` in the browser route: the rakazo-page-browser
    /// helper over exec stdin (argv copy omitted for saved-login acts).
    async fn run_page_browser_helper(
        &self,
        container_id: &str,
        screen: &ManagedScreen,
        command: &str,
        body_json: &str,
        carries_saved_login: bool,
    ) -> Result<ExecOutcome, BackendError> {
        let mut argv = vec![
            "/usr/local/bin/rakazo-page-browser".to_string(),
            command.to_string(),
        ];
        if !carries_saved_login {
            argv.push(body_json.to_string());
        }
        let mut env = vec![
            format!("DISPLAY={}", screen.layout.display),
            format!("RAKAZO_CDP_PORT={}", screen.layout.debug_port),
            "HOME=/home/rakazo".to_string(),
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
            "RAKAZO_BROWSER_WATCH_STDIN=1".to_string(),
            "RAKAZO_BROWSER_ARGS_STDIN=1".to_string(),
        ];
        if let Some(upload_max) = std::env::var_os("RAKAZO_BROWSER_UPLOAD_MAX_BYTES") {
            env.push(format!(
                "RAKAZO_BROWSER_UPLOAD_MAX_BYTES={}",
                upload_max.to_string_lossy()
            ));
        }
        self.exec_in(
            container_id,
            argv,
            Some(env),
            Some(format!("{body_json}\n").into_bytes()),
            Some(PAGE_BROWSER_TIMEOUT_MS),
            None,
        )
        .await
    }

    /// TS `controlDesktop` (computer-control.ts) over raw HTTP/1.1.
    async fn control_desktop(
        endpoint: &(String, String),
        actions: &[ComputerAction],
        display: &str,
        browser_profile: &str,
        observe: bool,
        settle_ms: u64,
    ) -> Result<ControlOutcome, ControlFailure> {
        let steps = container_action_steps(actions, display, Some(browser_profile))
            .map_err(ControlFailure::Failed)?;
        let timeout_ms = computer_control_timeout_ms(actions, settle_ms as f64);
        let Some((host, port, path)) = parse_http_url(&endpoint.0) else {
            return Err(ControlFailure::Failed(format!(
                "invalid computer control endpoint: {}",
                endpoint.0
            )));
        };
        let body = serde_json::to_vec(&json!({
            "steps": steps,
            "display": display,
            "observe": observe,
            "settleMs": settle_ms,
        }))
        .map_err(|e| ControlFailure::Failed(e.to_string()))?;
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            endpoint.1,
            body.len()
        );
        let mut request_bytes = request.into_bytes();
        request_bytes.extend_from_slice(&body);
        let (status, payload_bytes) = http_round_trip(
            &host,
            port,
            &request_bytes,
            Duration::from_millis(timeout_ms),
            MAX_CONTROL_RESPONSE_BYTES + 64 * 1024,
        )
        .await
        .map_err(|failure| match failure {
            HttpFailure::Connect => ControlFailure::Unavailable,
            HttpFailure::Timeout => {
                ControlFailure::Failed("computer control timed out".to_string())
            }
            HttpFailure::Io(message) => ControlFailure::Failed(message),
            HttpFailure::TooLarge => {
                ControlFailure::Failed("computer control response too large".to_string())
            }
        })?;
        if payload_bytes.len() > MAX_CONTROL_RESPONSE_BYTES {
            return Err(ControlFailure::Failed(
                "computer control response too large".to_string(),
            ));
        }
        let payload: Value = serde_json::from_slice(&payload_bytes)
            .map_err(|e| ControlFailure::Failed(e.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(ControlFailure::Failed(control_error_field(&payload)));
        }
        let Some(completed) = payload
            .get("completed")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .map(|n| n as i64)
        else {
            return Err(ControlFailure::Failed(
                "computer control returned no completion count".to_string(),
            ));
        };
        let observation = payload
            .get("observation")
            .filter(|value| match value {
                Value::Null | Value::Bool(false) => false,
                Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
                Value::String(s) => !s.is_empty(),
                _ => true,
            })
            .cloned();
        Ok(ControlOutcome {
            completed,
            observation,
        })
    }
}

/// The page-browser helper body: the route-validated payload when
/// supplied, else a synthesis from the trait fields (TS `body`).
fn browser_payload(request: &BrowserRequest) -> Value {
    if request.payload.is_object()
        && !request
            .payload
            .as_object()
            .is_some_and(|map| map.is_empty())
    {
        return request.payload.clone();
    }
    let mut payload = json!({ "command": request.command });
    match request.command.as_str() {
        "navigate" => {
            if let Some(url) = &request.url {
                payload["url"] = json!(url);
            }
            if let Some(downloads) = &request.downloads {
                payload["downloads"] = json!(downloads);
            }
        }
        "act" => {
            payload["actions"] = json!([]);
            if let Some(downloads) = &request.downloads {
                payload["downloads"] = json!(downloads);
            }
        }
        "snapshot" => {
            if let Some(downloads) = &request.downloads {
                payload["downloads"] = json!(downloads);
            }
        }
        _ => {}
    }
    payload
}

/// Raw HTTP/1.1 failure phases for the control/readiness clients.
enum HttpFailure {
    Connect,
    Timeout,
    Io(String),
    TooLarge,
}

fn parse_http_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, tail)) => (authority, format!("/{tail}")),
        None => (rest, "/".to_string()),
    };
    if let Some(v6) = authority.strip_prefix('[') {
        let end = v6.find(']')?;
        let host = v6[..end].to_string();
        let port = v6[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(80);
        return Some((host, port, path));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => {
            Some((host.to_string(), port.parse::<u16>().unwrap_or(80), path))
        }
        _ if !authority.is_empty() => Some((authority.to_string(), 80, path)),
        _ => None,
    }
}

fn control_error_field(payload: &Value) -> String {
    match payload.get("error") {
        None | Some(Value::Null) => "computer control failed".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(_) => "[object Object]".to_string(),
    }
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

/// Decode a chunked body; `None` when more bytes are needed.
fn decode_chunked(body: &[u8]) -> Option<Result<Vec<u8>, String>> {
    let mut out: Vec<u8> = Vec::new();
    let mut rest = body;
    loop {
        let line_end = rest.windows(2).position(|w| w == b"\r\n")?;
        let line = std::str::from_utf8(&rest[..line_end]).ok()?;
        let size_str = line.split(';').next()?.trim();
        let size = match usize::from_str_radix(size_str, 16) {
            Ok(size) => size,
            Err(_) => return Some(Err("invalid chunked HTTP response".to_string())),
        };
        rest = &rest[line_end + 2..];
        if size == 0 {
            // Terminal chunk: an empty trailer line (or trailers then one).
            if rest.starts_with(b"\r\n") {
                return Some(Ok(out));
            }
            if rest.windows(4).any(|w| w == b"\r\n\r\n") {
                return Some(Ok(out));
            }
            return None;
        }
        if rest.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

/// Parse a complete HTTP response when its framing is satisfied.
fn http_response_complete(bytes: &[u8]) -> Option<Result<(u16, Vec<u8>), String>> {
    let header_end = find_header_end(bytes)?;
    let head = std::str::from_utf8(&bytes[..header_end]).ok()?;
    let mut lines = head.lines();
    let status_line = lines.next()?;
    let status: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => {
                    content_length = value.trim().parse().ok();
                }
                "transfer-encoding" => {
                    chunked = value.to_ascii_lowercase().contains("chunked");
                }
                _ => {}
            }
        }
    }
    let body = &bytes[header_end..];
    if chunked {
        return decode_chunked(body).map(|result| result.map(|decoded| (status, decoded)));
    }
    if let Some(len) = content_length {
        if body.len() >= len {
            return Some(Ok((status, body[..len].to_vec())));
        }
        return None;
    }
    None
}

/// Parse a response at EOF (close-delimited bodies allowed here).
fn finish_http_response(bytes: &[u8]) -> Result<(u16, Vec<u8>), String> {
    if let Some(parsed) = http_response_complete(bytes) {
        return parsed;
    }
    let header_end =
        find_header_end(bytes).ok_or_else(|| "incomplete HTTP response".to_string())?;
    let head = std::str::from_utf8(&bytes[..header_end])
        .map_err(|_| "invalid HTTP response".to_string())?;
    let mut lines = head.lines();
    let status_line = lines.next().ok_or("invalid HTTP response")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|token| token.parse().ok())
        .ok_or("invalid HTTP response")?;
    let mut chunked = false;
    let mut known_length = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => known_length = true,
                "transfer-encoding" => {
                    chunked = value.to_ascii_lowercase().contains("chunked");
                }
                _ => {}
            }
        }
    }
    if chunked || known_length {
        return Err("incomplete HTTP response".to_string());
    }
    Ok((status, bytes[header_end..].to_vec()))
}

/// One HTTP/1.1 round trip over raw TCP (`Connection: close`), bounded by
/// `timeout` overall and `cap` buffered bytes. Framing (content-length /
/// chunked) completes the response without waiting for EOF.
async fn http_round_trip(
    host: &str,
    port: u16,
    request: &[u8],
    timeout: Duration,
    cap: usize,
) -> Result<(u16, Vec<u8>), HttpFailure> {
    let deadline = Instant::now() + timeout;
    let mut stream = match tokio::time::timeout(timeout, TcpStream::connect((host, port))).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(_)) => {
            return Err(HttpFailure::Connect);
        }
        Err(_) => return Err(HttpFailure::Timeout),
    };
    let remaining = || deadline.saturating_duration_since(Instant::now());
    match tokio::time::timeout(remaining(), stream.write_all(request)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(HttpFailure::Io(err.to_string())),
        Err(_) => return Err(HttpFailure::Timeout),
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        if let Some(parsed) = http_response_complete(&buf) {
            return parsed.map_err(HttpFailure::Io);
        }
        if buf.len() > cap {
            return Err(HttpFailure::TooLarge);
        }
        if remaining().is_zero() {
            return Err(HttpFailure::Timeout);
        }
        match tokio::time::timeout(remaining(), stream.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
            Ok(Err(err)) => return Err(HttpFailure::Io(err.to_string())),
            Err(_) => return Err(HttpFailure::Timeout),
        }
    }
    if let Some(parsed) = http_response_complete(&buf) {
        return parsed.map_err(HttpFailure::Io);
    }
    finish_http_response(&buf).map_err(HttpFailure::Io)
}

impl ComputerBackend for DockerBackend {
    fn create<'a>(
        &'a self,
        spec: &'a ComputerSpecConfig,
        request: CreateComputerRequest,
    ) -> BoxFuture<'a, Result<CreateComputerOutcome, BackendError>> {
        Box::pin(async move {
            let name = container_name_for(&request.bot_id);
            if let Some(existing) = self.find_by_name(&name).await {
                if existing.bot_id == request.bot_id && existing.space_id == request.space_id {
                    // TODO(deferred): routes.ts resume drift matching (image,
                    // mounts, GPU, DNS, locale, control publication). Any
                    // existing container for this bot+space resumes here.
                    let started = !existing.running;
                    if started {
                        self.docker
                            .start_container(&existing.id, None)
                            .await
                            .map_err(map_docker_error)?;
                    }
                    return Ok(CreateComputerOutcome {
                        id: existing.id,
                        image: spec.image.clone(),
                        resumed: true,
                        started: Some(started),
                    });
                }
                // Name taken by another bot/space: remove it (TS replace path
                // removes the incompatible existing computer first).
                self.docker
                    .remove_container(
                        &existing.id,
                        Some(RemoveContainerOptions {
                            force: true,
                            ..Default::default()
                        }),
                    )
                    .await
                    .map_err(map_docker_error)?;
            }

            let mut env: Vec<String> = COMPUTER_CACHE_ENV
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            env.extend(
                [
                    "DISPLAY=:1",
                    "HOME=/home/rakazo",
                    "PATH=/home/rakazo/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                    "NPM_CONFIG_PREFIX=/home/rakazo/.local",
                    "PIP_USER=1",
                ]
                .iter()
                .map(|s| s.to_string()),
            );
            // Per-computer control token (TS randomUUID per create).
            env.push(format!("RAKAZO_COMPUTER_CONTROL_TOKEN={}", Uuid::new_v4()));
            if let Some(timezone) = &request.timezone {
                env.push(format!("TZ={timezone}"));
            }
            if let Some(language) = &request.language {
                env.push(format!("LANGUAGE={language}"));
            }
            if let Some(pac_url) = &spec.browser_proxy_pac_url {
                env.push(format!("RAKAZO_BROWSER_PROXY_PAC_URL={pac_url}"));
            }

            let mut labels: HashMap<String, String> = HashMap::new();
            labels.insert("rakazo.managed".into(), "true".into());
            labels.insert("rakazo.botId".into(), request.bot_id.clone());
            labels.insert("rakazo.spaceId".into(), request.space_id.clone());

            let view_key = format!("{SCREEN_VIEW_PORT}/tcp");
            let mut port_bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
            port_bindings.insert(
                view_key.clone(),
                Some(vec![PortBinding {
                    host_ip: Some("127.0.0.1".into()),
                    host_port: Some("0".into()),
                }]),
            );
            // TS computerPortBindings: SANDBOX_CONTROL_VIA_LOOPBACK also
            // publishes the control port on loopback (Docker Desktop hosts).
            let mut exposed_ports = vec![view_key];
            if self.control_via_loopback {
                let control_key = format!("{COMPUTER_CONTROL_PORT}/tcp");
                port_bindings.insert(
                    control_key.clone(),
                    Some(vec![PortBinding {
                        host_ip: Some("127.0.0.1".into()),
                        host_port: Some("0".into()),
                    }]),
                );
                exposed_ports.push(control_key);
            }

            let mounts: Option<Vec<Mount>> = if spec.mounts.is_empty() {
                None
            } else {
                Some(
                    spec.mounts
                        .iter()
                        .map(|m| Mount {
                            typ: Some(bollard::models::MountType::BIND),
                            source: Some(m.source.clone()),
                            target: Some(m.target.clone()),
                            read_only: Some(m.read_only),
                            bind_options: m.propagation_rslave.then_some(
                                bollard::models::MountBindOptions {
                                    propagation: Some(
                                        bollard::models::MountBindOptionsPropagationEnum::RSLAVE,
                                    ),
                                    ..Default::default()
                                },
                            ),
                            ..Default::default()
                        })
                        .collect(),
                )
            };

            let host_config = HostConfig {
                binds: Some(vec![format!("{}:/home/rakazo", request.home_path)]),
                mounts,
                port_bindings: Some(port_bindings),
                shm_size: Some(256 * 1024 * 1024),
                cap_drop: Some(vec!["ALL".into()]),
                security_opt: Some(vec!["no-new-privileges:true".into()]),
                memory: Some(spec.resource_limits.memory),
                memory_swap: Some(spec.resource_limits.memory_swap),
                nano_cpus: Some(spec.resource_limits.nano_cpus),
                pids_limit: Some(spec.resource_limits.pids_limit),
                auto_remove: Some(false),
                network_mode: Some("bridge".into()),
                dns: spec.dns.clone(),
                device_requests: spec.compute_gpus.map(|count| {
                    vec![DeviceRequest {
                        count: Some(count),
                        capabilities: Some(vec![vec!["gpu".into()]]),
                        ..Default::default()
                    }]
                }),
                ..Default::default()
            };

            let options = CreateContainerOptionsBuilder::default().name(&name).build();
            let config = ContainerCreateBody {
                image: Some(spec.image.clone()),
                user: Some(COMPUTER_USER.to_string()),
                tty: Some(true),
                env: Some(env),
                labels: Some(labels),
                exposed_ports: Some(exposed_ports),
                working_dir: Some("/home/rakazo".into()),
                host_config: Some(host_config),
                ..Default::default()
            };
            let created = self
                .docker
                .create_container(Some(options), config)
                .await
                .map_err(map_docker_error)?;
            self.docker
                .start_container(&created.id, None)
                .await
                .map_err(map_docker_error)?;
            Ok(CreateComputerOutcome {
                id: created.id,
                image: spec.image.clone(),
                resumed: false,
                started: None,
            })
        })
    }

    fn get<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<ComputerRecord, BackendError>> {
        Box::pin(async move {
            let (record, labels) = self.inspect_record(id).await?;
            if labels.get("rakazo.managed").map(String::as_str) != Some("true") {
                return Err(BackendError::NotFound);
            }
            check_identity(&record.bot_id, &record.space_id, identity)?;
            Ok(record)
        })
    }

    fn list<'a>(&'a self, identity: &'a ComputerIdentity) -> BoxFuture<'a, Vec<ComputerRecord>> {
        Box::pin(async move {
            let options = ListContainersOptionsBuilder::default().all(true).build();
            let summaries = match self.docker.list_containers(Some(options)).await {
                Ok(summaries) => summaries,
                Err(_) => return Vec::new(),
            };
            let mut records: Vec<ComputerRecord> = Vec::new();
            for summary in summaries {
                if summary
                    .labels
                    .as_ref()
                    .and_then(|l| l.get("rakazo.managed"))
                    .map(String::as_str)
                    != Some("true")
                {
                    continue;
                }
                let (bot_id, space_id) = labels_of(&summary);
                if identity.bot_id.as_ref().is_some_and(|b| b != bot_id) {
                    continue;
                }
                if identity.space_id.as_ref().is_some_and(|s| s != space_id) {
                    continue;
                }
                let running =
                    summary.state == Some(bollard::models::ContainerSummaryStateEnum::RUNNING);
                records.push(ComputerRecord {
                    id: summary.id.clone().unwrap_or_default(),
                    bot_id: bot_id.to_string(),
                    space_id: space_id.to_string(),
                    image: summary.image.clone().unwrap_or_default(),
                    running,
                });
            }
            records.sort_by(|a, b| a.id.cmp(&b.id));
            records
        })
    }

    fn count_for_space<'a>(&'a self, space_id: &'a str) -> BoxFuture<'a, usize> {
        Box::pin(async move {
            let identity = ComputerIdentity {
                space_id: Some(space_id.to_string()),
                ..Default::default()
            };
            self.list(&identity).await.len()
        })
    }

    fn stop<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let record = self.get(id, identity).await?;
            if record.running {
                // TS stopOrKill: stop, fall back to kill when it refuses.
                if self.docker.stop_container(id, None).await.is_err() {
                    // Best-effort kill; a still-running container surfaces on
                    // the next inspect rather than as a stop-route error.
                    let _ = self.docker.kill_container(id, None).await;
                }
                // TODO(deferred): browser-profile checkpoint before stop
                // (quiesceBrowserProfilesCommand) and network reclaim.
            }
            // TS clears the screen registry on stop (routes.ts stop).
            self.clear_screen_registry(id);
            Ok(())
        })
    }

    fn delete<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let record = self.get(id, identity).await?;
            match self
                .docker
                .remove_container(
                    &record.id,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
            {
                Ok(()) => {
                    self.clear_screen_registry(id);
                    Ok(())
                }
                Err(e) => {
                    let mapped = map_docker_error(e);
                    // TS: already-gone is deleted.
                    if mapped == BackendError::NotFound {
                        self.clear_screen_registry(id);
                        Ok(())
                    } else {
                        Err(mapped)
                    }
                }
            }
        })
    }

    fn browser<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        request: BrowserRequest,
    ) -> BoxFuture<'a, Result<serde_json::Value, BackendError>> {
        Box::pin(async move {
            // TS route body: the validated payload, or a synthesis from
            // the trait fields for direct callers.
            let payload = browser_payload(&request);
            let body_json =
                serde_json::to_string(&payload).map_err(|e| BackendError::Other(e.to_string()))?;
            let carries_saved_login = request.command == "act"
                && payload
                    .get("actions")
                    .and_then(Value::as_array)
                    .is_some_and(|steps| {
                        steps.iter().any(|step| {
                            matches!(step.get("origin"), Some(value) if !value.is_null() && value != &Value::Bool(false) && value != &Value::String(String::new()))
                        })
                    });
            let first = self.managed_screen(id, identity, true, true).await?;
            let mut result = self
                .run_page_browser_helper(
                    id,
                    &first,
                    &request.command,
                    &body_json,
                    carries_saved_login,
                )
                .await?;
            if first.reused
                && request.command != "purchase_check"
                && page_browser_not_ready(result.code, &result.stdout)
            {
                let second = self.managed_screen(id, identity, true, false).await?;
                result = self
                    .run_page_browser_helper(
                        id,
                        &second,
                        &request.command,
                        &body_json,
                        carries_saved_login,
                    )
                    .await?;
            }
            if result.code == 2
                && result.stdout.len() <= 512 * 1024
                && let Some(refused) = refused_command(&result.stdout)
            {
                return Ok(refused);
            }
            if result.code != 0 || result.stdout.len() > 512 * 1024 {
                let message = if result.stderr.contains("command timed out") {
                    format!(
                        "Page browser timed out; the page may be busy or blocked by a dialog. {}",
                        if request.command == "act" {
                            "Inspect the screen before continuing."
                        } else {
                            "Retry once before using other tools."
                        }
                    )
                } else {
                    "Page browser unavailable or interrupted. Inspect the screen before continuing."
                        .to_string()
                };
                return Err(BackendError::Other(message));
            }
            serde_json::from_str(&result.stdout).map_err(|e| BackendError::Other(e.to_string()))
        })
    }

    fn observe<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<Observation, BackendError>> {
        Box::pin(async move {
            let screen = self.managed_screen(id, identity, true, false).await?;
            // TS preferComputerControl: any control failure (including a
            // missing/unparseable observation) falls back to exec capture.
            if let Some(endpoint) = self.control_endpoint(&screen.info)
                && let Ok(outcome) = Self::control_desktop(
                    &endpoint,
                    &[],
                    &screen.layout.display,
                    &screen.browser_profile,
                    true,
                    0,
                )
                .await
                && let Some(observation) = outcome
                    .observation
                    .as_ref()
                    .and_then(|value| serde_json::from_value(value.clone()).ok())
            {
                return Ok(observation);
            }
            self.observe_exec(id, &screen.layout.display).await
        })
    }

    fn actions<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        actions: Vec<ComputerAction>,
        observe: bool,
        settle_ms: u64,
    ) -> BoxFuture<'a, Result<ActionsOutcome, BackendError>> {
        Box::pin(async move {
            let screen = self.managed_screen(id, identity, true, false).await?;
            let labels = screen
                .info
                .config
                .as_ref()
                .and_then(|config| config.labels.clone());
            let control = self
                .control_endpoint(&screen.info)
                .filter(|_| control_handles_actions(labels.as_ref(), &actions));
            let mut control_result: Option<ControlOutcome> = None;
            let mut replay = true;
            if let Some(endpoint) = control {
                match Self::control_desktop(
                    &endpoint,
                    &actions,
                    &screen.layout.display,
                    &screen.browser_profile,
                    observe,
                    settle_ms,
                )
                .await
                {
                    Ok(outcome) => {
                        control_result = Some(outcome);
                        replay = false;
                    }
                    Err(ControlFailure::Failed(message)) => {
                        return Err(BackendError::Other(message));
                    }
                    Err(ControlFailure::Unavailable) => {}
                }
            }
            if replay {
                if !actions.is_empty() {
                    self.apply_actions_exec(
                        id,
                        &actions,
                        &screen.layout.display,
                        &screen.browser_profile,
                    )
                    .await?;
                }
                if settle_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(settle_ms)).await;
                }
            }
            let completed = control_result
                .as_ref()
                .map(|outcome| outcome.completed)
                .unwrap_or(actions.len() as i64);
            let observation = if !observe {
                None
            } else if let Some(parsed) = control_result
                .as_ref()
                .and_then(|outcome| outcome.observation.as_ref())
                .and_then(|value| serde_json::from_value(value.clone()).ok())
            {
                Some(parsed)
            } else {
                Some(self.observe_exec(id, &screen.layout.display).await?)
            };
            Ok(ActionsOutcome {
                // TS reports the control count or the action count; the
                // trait field is a count of completed actions.
                completed: completed.max(0) as usize,
                observation,
            })
        })
    }

    fn list_files<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        relative: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileEntry>, BackendError>> {
        Box::pin(async move {
            let relative = normalize_workspace_relative(relative)?;
            let record = self.get(id, identity).await?;
            let target = workspace_target(&relative);
            // TS list script (routes.ts GET /computers/:id/files).
            let script = [
                "import json, os, stat, sys",
                "root, rel = sys.argv[1], sys.argv[2]",
                "out = []",
                "for item in os.scandir(root):",
                "  if item.is_symlink(): continue",
                "  info = item.stat(follow_symlinks=False)",
                "  child = '/'.join(x for x in (rel, item.name) if x)",
                "  out.append({'path': child, 'kind': 'dir' if item.is_dir(follow_symlinks=False) else 'file', 'size': info.st_size, **({'executable': True} if item.is_file(follow_symlinks=False) and bool(info.st_mode & stat.S_IXUSR) else {})})",
                "print(json.dumps(sorted(out, key=lambda x: x['path'])))",
            ]
            .join("\n");
            let outcome = self
                .exec_argv(
                    &record.id,
                    ExecRequest {
                        argv: vec!["python3".into(), "-c".into(), script, target, relative],
                        cwd: None,
                        env: HashMap::new(),
                        timeout_ms: None,
                    },
                )
                .await?;
            if outcome.code != 0 {
                let message = outcome.stderr.trim();
                return Err(BackendError::FileNotFound(if message.is_empty() {
                    "directory not found".to_string()
                } else {
                    message.to_string()
                }));
            }
            serde_json::from_str(&outcome.stdout)
                .map_err(|e| BackendError::Other(format!("computer file list: {e}")))
        })
    }

    fn read_file<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        relative: &'a str,
        max_bytes: Option<u64>,
    ) -> BoxFuture<'a, Result<Vec<u8>, BackendError>> {
        Box::pin(async move {
            let relative = normalize_workspace_relative(relative)?;
            let record = self.get(id, identity).await?;
            let target = workspace_target(&relative);
            // TS read script (routes.ts GET /computers/:id/files?mode=read);
            // exit 42 means the file exceeds maxBytes.
            let script = [
                "import base64, sys",
                "target, limit = sys.argv[1], int(sys.argv[2])",
                "with open(target, 'rb') as source:",
                "  content = source.read() if limit < 0 else source.read(limit + 1)",
                "if limit >= 0 and len(content) > limit: sys.exit(42)",
                "sys.stdout.write(base64.b64encode(content).decode())",
            ]
            .join("\n");
            let limit = max_bytes.map_or("-1".to_string(), |max| max.to_string());
            let outcome = self
                .exec_argv(
                    &record.id,
                    ExecRequest {
                        argv: vec!["python3".into(), "-c".into(), script, target, limit],
                        cwd: None,
                        env: HashMap::new(),
                        timeout_ms: None,
                    },
                )
                .await?;
            if outcome.code == 42 {
                return Err(BackendError::TooLarge(format!(
                    "computer file exceeds {} bytes",
                    max_bytes.unwrap_or(0)
                )));
            }
            if outcome.code != 0 {
                let message = outcome.stderr.trim();
                return Err(BackendError::FileNotFound(if message.is_empty() {
                    "file not found".to_string()
                } else {
                    message.to_string()
                }));
            }
            BASE64
                .decode(outcome.stdout.trim())
                .map_err(|e| BackendError::Other(format!("computer file content: {e}")))
        })
    }

    fn write_file<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        relative: &'a str,
        content: Vec<u8>,
        executable: bool,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let relative = normalize_workspace_relative(relative)?;
            let record = self.get(id, identity).await?;
            let target = workspace_target(&relative);
            // TS writeContainerFile streams content over exec stdin; this
            // backend has no stdin attach yet, so content rides base64 in
            // argv (see module docs).
            let script = [
                "import base64, os, sys",
                "target = sys.argv[1]",
                "os.makedirs(os.path.dirname(target), exist_ok=True)",
                "with open(target, 'wb') as f: f.write(base64.b64decode(sys.argv[2]))",
                "os.chmod(target, int(sys.argv[3], 8))",
            ]
            .join("\n");
            let mode = if executable { "0o700" } else { "0o600" };
            let outcome = self
                .exec_argv(
                    &record.id,
                    ExecRequest {
                        argv: vec![
                            "python3".into(),
                            "-c".into(),
                            script,
                            target,
                            BASE64.encode(&content),
                            mode.to_string(),
                        ],
                        cwd: None,
                        env: HashMap::new(),
                        timeout_ms: None,
                    },
                )
                .await?;
            if outcome.code != 0 {
                let message = outcome.stderr.trim();
                return Err(BackendError::Other(if message.is_empty() {
                    "file write failed".to_string()
                } else {
                    message.to_string()
                }));
            }
            Ok(())
        })
    }

    fn get_screen<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<String, BackendError>> {
        Box::pin(async move {
            let screen = self.managed_screen(id, identity, false, false).await?;
            let url = self
                .published_screen_url(id, Some(screen.info.clone()), &screen.layout.view_port)
                .await?;
            Ok(screen_url_with_token(&url, &screen.view_token))
        })
    }

    fn set_screen_mode<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        interactive: bool,
        control_token: Option<String>,
        revoke_control: Option<bool>,
    ) -> BoxFuture<'a, Result<String, BackendError>> {
        Box::pin(async move {
            let (_record, initial_info) = self.managed_record_info(id, identity).await?;
            let lock = self.screen_lock_for(id);
            let screen = {
                let _guard = lock.lock().await;
                let restore_control = !interactive && revoke_control == Some(false);
                let screen = self
                    .ensure_managed_screen(id, identity, restore_control)
                    .await?;
                if interactive || revoke_control != Some(false) {
                    let changed = self
                        .set_interactive_screen(
                            id,
                            interactive,
                            control_token.as_deref(),
                            &screen.layout,
                        )
                        .await?;
                    if changed {
                        let key = screen.screen_key.clone();
                        let token = control_token.clone();
                        self.update_slot(id, &key, move |slot| {
                            if interactive {
                                slot.controlled = true;
                                slot.control_token = token;
                            } else {
                                slot.controlled = false;
                                slot.control_token = None;
                                if slot.idle_at.is_some() {
                                    slot.idle_at = Some(now_ms());
                                }
                            }
                        });
                    }
                }
                screen
            };
            let port = if interactive {
                &screen.layout.control_port
            } else {
                &screen.layout.view_port
            };
            let url = self
                .published_screen_url(id, Some(initial_info), port)
                .await?;
            let token = if interactive {
                control_token.unwrap_or_default()
            } else {
                screen.view_token.clone()
            };
            Ok(screen_url_with_token(&url, &token))
        })
    }

    fn terminal<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        control_token: &'a str,
        cwd: &'a str,
    ) -> BoxFuture<'a, Result<String, BackendError>> {
        Box::pin(async move {
            let (_record, initial_info) = self.managed_record_info(id, identity).await?;
            let target_cwd = workspace_target(&normalize_workspace_relative(cwd)?);
            let terminal_token = Uuid::new_v4().to_string();
            let layout = {
                let lock = self.screen_lock_for(id);
                let _guard = lock.lock().await;
                let screen = self.ensure_managed_screen(id, identity, false).await?;
                let script = terminal_command(
                    control_token,
                    &terminal_token,
                    &target_cwd,
                    &DOCKER_DESKTOP_ENV,
                    &screen.layout,
                )
                .map_err(BackendError::Other)?;
                let outcome = self
                    .exec_in(
                        id,
                        vec!["bash".to_string(), "-c".to_string(), script],
                        Some(computer_command_env(Some(&screen.layout))),
                        None,
                        None,
                        None,
                    )
                    .await?;
                if outcome.code == 75 {
                    return Err(BackendError::ControlReleased);
                }
                if outcome.code != 0 {
                    return Err(BackendError::Other(
                        nonempty_or(&outcome.stderr, "terminal failed to start").to_string(),
                    ));
                }
                screen.layout
            };
            let url = self
                .published_screen_url(id, Some(initial_info), &layout.control_port)
                .await?;
            Ok(screen_url_with_token(&url, &terminal_token))
        })
    }

    fn input<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        input: SandboxInput,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let screen = self.managed_screen(id, identity, true, false).await?;
            let mut argv = vec![
                "env".to_string(),
                format!("DISPLAY={}", screen.layout.display),
            ];
            argv.extend(xdotool_command(&input));
            let outcome = self.exec_in(id, argv, None, None, None, None).await?;
            if outcome.code != 0 {
                return Err(BackendError::Other("input failed".to_string()));
            }
            Ok(())
        })
    }

    fn release_screen<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        cancel_run_work: bool,
        preserve_screen: bool,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            self.managed_record_info(id, identity).await?;
            let lock = self.screen_lock_for(id);
            let _guard = lock.lock().await;
            let info = self.inspect_full(id).await?;
            let started_at = info.state.as_ref().and_then(|s| s.started_at.clone());
            let has_registry = self.current_screens_exist(id, started_at.as_deref());
            let key = screen_key(id, identity);
            let index = if has_registry {
                let mut assigned = self.assigned_snapshot(id).unwrap_or_default();
                let index = release_assigned_screen(
                    &mut assigned,
                    &key,
                    identity.screen_lease_id.as_deref(),
                );
                self.store_assigned(id, assigned);
                index
            } else {
                None
            };
            if preserve_screen {
                if has_registry && let Some(index) = index {
                    let layout =
                        screen_ports(index, &DOCKER_DESKTOP_ENV).map_err(BackendError::Other)?;
                    let script = interactive_screen_command(false, None, &layout)
                        .map_err(BackendError::Other)?;
                    let control_released = match self.bash_exec(id, &script).await {
                        Ok(outcome) => outcome.code == 0,
                        Err(_) => false,
                    };
                    if control_released {
                        let mut assigned = self.assigned_snapshot(id).unwrap_or_default();
                        complete_warm_released_screen(&mut assigned, &key, index, now_ms());
                        self.store_assigned(id, assigned);
                    } else {
                        let script = self.stop_extra_script(index, &key)?;
                        self.teardown_released(id, &key, index, &script, false)
                            .await?;
                    }
                }
            } else {
                let stop = screen_release_stop_command(index, has_registry, cancel_run_work, &key)
                    .map_err(BackendError::Other)?;
                if has_registry && let Some(index) = index {
                    self.teardown_released(id, &key, index, &stop, !cancel_run_work)
                        .await?;
                } else if !stop.is_empty() {
                    let outcome = self.bash_exec(id, &stop).await?;
                    if outcome.code != 0 {
                        return Err(BackendError::Other(
                            nonempty_or(&outcome.stderr, "computer screen failed to stop")
                                .to_string(),
                        ));
                    }
                }
            }
            Ok(())
        })
    }

    fn exec<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutcome, BackendError>> {
        Box::pin(async move {
            let record = self.get(id, identity).await?;
            if !record.running {
                return Err(BackendError::NotRunning);
            }
            self.exec_argv(&record.id, request).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> ComputerIdentity {
        ComputerIdentity {
            bot_id: Some("bot-1".into()),
            space_id: Some("space-1".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn docker_screen_paths_drive_the_daemon_not_501() {
        // No daemon is assumed at 127.0.0.1:2375 and no container "any"
        // exists: every screen/browser path must reach the daemon layer
        // (connection error or a typed lookup error), never the old
        // typed NotYetPorted refusal.
        let backend = DockerBackend::connect_http("http://127.0.0.1:2375").unwrap();
        let who = identity();
        let observe = backend.observe("any", &who).await;
        assert!(
            !matches!(observe, Err(BackendError::NotYetPorted(_))),
            "{observe:?}"
        );
        let screen = backend.get_screen("any", &who).await;
        assert!(
            !matches!(screen, Err(BackendError::NotYetPorted(_))),
            "{screen:?}"
        );
        let mode = backend
            .set_screen_mode("any", &who, false, None, None)
            .await;
        assert!(
            !matches!(mode, Err(BackendError::NotYetPorted(_))),
            "{mode:?}"
        );
        let released = backend.release_screen("any", &who, false, false).await;
        assert!(
            !matches!(released, Err(BackendError::NotYetPorted(_))),
            "{released:?}"
        );
        let terminal = backend.terminal("any", &who, "tok-1", "").await;
        assert!(
            !matches!(terminal, Err(BackendError::NotYetPorted(_))),
            "{terminal:?}"
        );
        let browser = backend
            .browser(
                "any",
                &who,
                BrowserRequest {
                    command: "snapshot".into(),
                    url: None,
                    downloads: None,
                    action_count: 0,
                    payload: serde_json::Value::Null,
                },
            )
            .await;
        assert!(
            !matches!(browser, Err(BackendError::NotYetPorted(_))),
            "{browser:?}"
        );
    }

    #[test]
    fn browser_payload_prefers_route_payload_and_synthesizes() {
        let routed = BrowserRequest {
            command: "act".into(),
            url: None,
            downloads: Some("downloads".into()),
            action_count: 1,
            payload: json!({ "command": "act", "actions": [{ "kind": "click", "ref": "r1", "origin": "https://shop.test" }] }),
        };
        assert_eq!(browser_payload(&routed)["actions"][0]["ref"], "r1");
        let direct = BrowserRequest {
            command: "navigate".into(),
            url: Some("https://example.test".into()),
            downloads: None,
            action_count: 0,
            payload: Value::Null,
        };
        let synthesized = browser_payload(&direct);
        assert_eq!(synthesized["command"], "navigate");
        assert_eq!(synthesized["url"], "https://example.test");
        assert!(synthesized.get("downloads").is_none());
    }

    #[test]
    fn http_url_and_response_parsing() {
        assert_eq!(
            parse_http_url("http://172.18.0.2:7070/v1/desktop"),
            Some(("172.18.0.2".to_string(), 7070, "/v1/desktop".to_string()))
        );
        assert_eq!(
            parse_http_url("http://127.0.0.1:49152/v1/desktop"),
            Some(("127.0.0.1".to_string(), 49152, "/v1/desktop".to_string()))
        );
        let complete =
            http_response_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloEXTRA")
                .unwrap()
                .unwrap();
        assert_eq!(complete, (200, b"hello".to_vec()));
        let chunked = http_response_complete(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        )
        .unwrap()
        .unwrap();
        assert_eq!(chunked, (200, b"hello".to_vec()));
        assert!(
            http_response_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort").is_none()
        );
    }

    #[tokio::test]
    async fn docker_files_reject_escaping_paths_before_any_io() {
        let backend = DockerBackend::connect_http("http://127.0.0.1:2375").unwrap();
        let who = identity();
        assert_eq!(
            backend.list_files("any", &who, "../escape").await,
            Err(BackendError::Other(
                "path escapes the computer workspace".to_string()
            ))
        );
        assert_eq!(
            backend
                .write_file("any", &who, "../escape", b"x".to_vec(), false)
                .await,
            Err(BackendError::Other(
                "path escapes the computer workspace".to_string()
            ))
        );
    }
}
