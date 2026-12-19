//! The `files` and `command` watch kinds (MEM-26 C1–C12): run a
//! bounded listing or a shell command on the bot's computer
//! (its member's own in a private chat), fingerprint what came
//! back, never store the output itself. TS source:
//! `readComputer` in `routine-watch.ts`, the path helpers in
//! `computer-support.ts`, and the sleep scheduling in
//! `computer-idle.ts`.
//!
//! The sandbox, vault and sleep seams are traits: the worker has
//! no provision lifecycle or vault command-environment wired yet
//! (TOOL-15/20, ORG-24), so production composition passes the
//! adapters-backed sandbox and no vault — exactly TS without the
//! optional deps. Member-computer creation on first use is
//! TOOL-20's ensure path (load-only here).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use rakazo_adapters::computer_providers::{create_from_env, descriptor};
use rakazo_adapters::computers::{
    CommandRequest, ComputerRef, NativeEnvironment, ProcessEvent, ProvisionRequest, SandboxError,
    SandboxProvider,
};
use rakazo_adapters::fake_sandbox::normalize_workspace_path;
use rakazo_adapters::types::{AbortSignal, AdapterContext};
use rakazo_computers::desktop_guard::protected_computer_lifecycle_refusal;
use rakazo_contracts::routines::StoredRoutineWatchState;
use rakazo_core::routines::watch::{
    compare_reading, read_items, sha256, stable_stringify, utf16_slice,
};
use rakazo_core::secret_values::redact_secrets;
use rakazo_db::{PgJobQueue, RoutineRepository, WatchComputerRow};

use super::{WatchError, WatchKind, WatchTarget};

/// Lists every file under each path as "path<TAB>size<TAB>mtime". A path that
/// does not exist is reported rather than read as "no files", which would make
/// a deleted folder look unchanged forever.
pub const FILES_SCRIPT: &str = r#"root="$1"; shift
if [ -n "$root" ]; then root=$(realpath -- "$root") || exit 1; fi
status=0
for p in "$@"; do
  if [ -e "$p" ]; then
    if [ -n "$root" ]; then
      actual=$(realpath -- "$p") || exit 1
      case "$actual" in "$root"|"$root"/*) ;; *) echo "Path escapes the bot folder" >&2; exit 1 ;; esac
    fi
    find -P "$p" -type f -printf '%p\t%s\t%T@\n' || status=1
  else printf 'MISSING\t%s\n' "$p"; fi
done
exit "$status""#;

const WORKSPACE: &str = "/home/rakazo";
const PROVISION_TIMEOUT_MS: u64 = 300_000;
const CHECK_TIMEOUT_MS: u64 = 120_000;
const MAX_DETAIL: usize = 500;
const DEFAULT_SANDBOX_IDLE_MS: i64 = 600_000;
const DEFAULT_ROUTINE_SANDBOX_IDLE_MS: i64 = 60_000;

/// A computer that has been provisioned for one check.
#[derive(Clone, Debug)]
pub struct ProvisionedWatchComputer {
    /// The provider reference id (TS `ComputerRef.id`).
    pub id: String,
    pub computer_id: String,
    pub kind: String,
    pub home_key: Option<String>,
    /// True when provisioning started a stopped computer.
    pub started: bool,
}

/// The sandbox seam behind the computer kinds.
#[async_trait]
pub trait WatchSandbox: Send + Sync {
    async fn provision(
        &self,
        row: &WatchComputerRow,
        ctx: &AdapterContext,
    ) -> Result<ProvisionedWatchComputer, WatchError>;
    async fn execute(
        &self,
        computer: &ProvisionedWatchComputer,
        request: &CommandRequest,
        ctx: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, WatchError>;
    fn graphical(&self, kind: &str) -> bool;
    fn native_shell(&self, kind: &str) -> bool;
    async fn native_environment(
        &self,
        computer: &ProvisionedWatchComputer,
        ctx: &AdapterContext,
    ) -> Option<NativeEnvironment>;
    async fn schedule_sleep(&self, computer_id: &str, not_after_ms: Option<i64>);
}

/// One vault item a command check sent its variables from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultItemUse {
    pub id: String,
    pub name: String,
    pub space_id: String,
    pub kind: &'static str,
}

/// The command variables of the owner's vault (MEM-26 C4).
#[derive(Clone, Debug, Default)]
pub struct WatchVaultEnv {
    pub env: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub used: Vec<VaultItemUse>,
    /// Every value to hide from output, encoded forms included.
    pub redactions: Vec<String>,
}

/// The vault seam (ORG-24's command environment when it lands).
#[async_trait]
pub trait WatchVault: Send + Sync {
    async fn command_environment(
        &self,
        space_id: &str,
        user_id: &str,
        bot_id: &str,
    ) -> Result<WatchVaultEnv, WatchError>;
    async fn login_password_redactions(
        &self,
        space_id: &str,
        user_id: &str,
        bot_id: &str,
    ) -> Vec<String>;
    async fn purchase_redactions(&self, space_id: &str, user_id: &str, bot_id: &str)
    -> Vec<String>;
    async fn record_use(&self, used: &[VaultItemUse]);
}

pub struct ComputerWatchKind {
    repo: RoutineRepository,
    sandbox: Arc<dyn WatchSandbox>,
    vault: Option<Arc<dyn WatchVault>>,
}

impl ComputerWatchKind {
    pub fn new(repo: RoutineRepository, sandbox: Arc<dyn WatchSandbox>) -> Self {
        Self {
            repo,
            sandbox,
            vault: None,
        }
    }

    pub fn with_vault(mut self, vault: Arc<dyn WatchVault>) -> Self {
        self.vault = Some(vault);
        self
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ComputerMode {
    Team,
    Dedicated,
}

fn parse_computer_mode(scope: &str) -> Result<ComputerMode, WatchError> {
    match scope {
        "team" => Ok(ComputerMode::Team),
        "dedicated" | "member" => Ok(ComputerMode::Dedicated),
        _ => Err(WatchError::Other),
    }
}

fn team_bot_workspace_directory(bot_id: &str) -> String {
    let normalized = normalize_workspace_path(bot_id).unwrap_or_else(|_| bot_id.to_owned());
    if normalized.is_empty() {
        "bots".to_owned()
    } else {
        format!("bots/{normalized}")
    }
}

fn watch_folder(mode: ComputerMode, bot_id: &str) -> String {
    match mode {
        ComputerMode::Team => format!("{WORKSPACE}/{}", team_bot_workspace_directory(bot_id)),
        ComputerMode::Dedicated => WORKSPACE.to_owned(),
    }
}

fn expand_home_prefix(value: &str) -> String {
    for prefix in ["~", "/home/rakazo", "\\home\\rakazo"] {
        if let Some(rest) = value.strip_prefix(prefix) {
            match rest.chars().next() {
                None => return "/".to_owned(),
                Some(sep @ ('/' | '\\')) => {
                    return format!("{sep}{rest}", rest = &rest[sep.len_utf8()..]);
                }
                _ => continue,
            }
        }
    }
    value.to_owned()
}

fn strip_virtual_workspace_root(value: &str) -> Option<String> {
    let portable = value.replace('\\', "/");
    if portable == "/" {
        return Some(String::new());
    }
    portable.strip_prefix('/').map(str::to_owned)
}

fn is_team_root_path(value: &str) -> bool {
    value == "shared"
        || value.starts_with("shared/")
        || value == "bots"
        || value.starts_with("bots/")
}

fn resolve_bot_workspace_path(mode: ComputerMode, bot_id: &str, raw_path: &str) -> String {
    let requested = expand_home_prefix(raw_path);
    if mode != ComputerMode::Team {
        return requested;
    }
    let explicit_root = strip_virtual_workspace_root(&requested);
    let normalized = normalize_workspace_path(explicit_root.as_deref().unwrap_or(&requested))
        .unwrap_or_default();
    if explicit_root.is_some() || is_team_root_path(&normalized) {
        return normalized;
    }
    if normalized.is_empty() {
        return team_bot_workspace_directory(bot_id);
    }
    format!("{}/{}", team_bot_workspace_directory(bot_id), normalized)
}

fn is_absolute(path: &str) -> bool {
    path.starts_with('/')
}

fn is_win32_absolute(path: &str) -> bool {
    path.starts_with('\\')
        || (path.len() >= 3
            && path.as_bytes()[1] == b':'
            && matches!(path.as_bytes()[2], b'/' | b'\\'))
}

/// TS `resolveBotWorkspaceCwd` for the cwd a check runs from.
fn resolve_bot_workspace_cwd(
    mode: ComputerMode,
    bot_id: &str,
    requested: Option<&str>,
) -> Option<String> {
    if mode != ComputerMode::Team {
        let requested = requested?;
        let expanded = expand_home_prefix(requested);
        if expanded == requested {
            return Some(requested.to_owned());
        }
        return strip_virtual_workspace_root(&expanded).filter(|path| !path.is_empty());
    }
    match requested {
        None | Some(".") => Some(team_bot_workspace_directory(bot_id)),
        Some(cwd) if is_absolute(cwd) || is_win32_absolute(cwd) => Some(cwd.to_owned()),
        Some(cwd) => Some(resolve_bot_workspace_path(mode, bot_id, cwd)),
    }
}

fn normalize_absolute(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    format!("/{}", segments.join("/"))
}

fn posix_resolve(base: &str, path: &str) -> String {
    if is_absolute(path) {
        normalize_absolute(path)
    } else {
        normalize_absolute(&format!("{base}/{path}"))
    }
}

fn posix_relative(from: &str, to: &str) -> String {
    let from_parts: Vec<&str> = from.split('/').filter(|part| !part.is_empty()).collect();
    let to_parts: Vec<&str> = to.split('/').filter(|part| !part.is_empty()).collect();
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let mut parts: Vec<&str> = vec![".."; from_parts.len() - common];
    parts.extend_from_slice(&to_parts[common..]);
    parts.join("/")
}

/// TS `resolveWatchPath`: team paths stay inside the bot's folder.
fn resolve_watch_path(mode: ComputerMode, bot_id: &str, path: &str) -> Result<String, WatchError> {
    let folder = watch_folder(mode, bot_id);
    let resolved = posix_resolve(&folder, path);
    if mode == ComputerMode::Team
        && resolved != folder
        && !resolved.starts_with(&format!("{folder}/"))
    {
        return Err(WatchError::Permanent(
            "The watched path must stay inside the bot's folder.".to_owned(),
        ));
    }
    Ok(resolved)
}

fn clip(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.encode_utf16().count() > MAX_DETAIL {
        format!("{}…", utf16_slice(trimmed, MAX_DETAIL))
    } else {
        trimmed.to_owned()
    }
}

fn native_shell_argv(command: &str, environment: &NativeEnvironment) -> Vec<String> {
    if environment.platform == "win32" {
        vec![
            environment.shell.clone(),
            "-NoLogo".to_owned(),
            "-NoProfile".to_owned(),
            "-NonInteractive".to_owned(),
            "-Command".to_owned(),
            command.to_owned(),
        ]
    } else {
        vec![
            environment.shell.clone(),
            "-lc".to_owned(),
            command.to_owned(),
        ]
    }
}

fn watch_context(target: &WatchTarget, now_ms: i64) -> AdapterContext {
    let operation_id = format!("watch:{}:{now_ms}", target.id);
    let mut ctx = AdapterContext::new(
        operation_id.clone(),
        target.space_id.clone(),
        target.user_id.clone(),
    );
    ctx.trace_id = operation_id;
    ctx.bot_id = Some(target.bot_id.clone());
    ctx
}

fn now_ms_of(now_iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(now_iso)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0)
}

/// TS `routineSandboxIdleMs` / C7.
fn routine_idle_ms() -> i64 {
    let idle = sandbox_idle_ms();
    let routine = std::env::var("ROUTINE_SANDBOX_IDLE_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|value| *value >= 30_000)
        .unwrap_or(DEFAULT_ROUTINE_SANDBOX_IDLE_MS);
    routine.min(idle)
}

fn sandbox_idle_ms() -> i64 {
    std::env::var("SANDBOX_IDLE_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|value| *value >= 30_000)
        .unwrap_or(DEFAULT_SANDBOX_IDLE_MS)
}

#[async_trait]
impl WatchKind for ComputerWatchKind {
    async fn check(
        &self,
        target: &WatchTarget,
        now_iso: &str,
    ) -> Result<super::WatchOutcome, WatchError> {
        let watch = &target.watch;
        let bot_row = self
            .repo
            .watch_bot_computer(&target.bot_id)
            .await
            .map_err(|_| WatchError::Other)?;
        let Some(bot_row) = bot_row else {
            return Err(WatchError::Permanent(
                "This bot has no computer to check.".to_owned(),
            ));
        };
        let row = if target.member_user_id.is_some() && bot_row.conversation_mode == "private" {
            let member = target.member_user_id.clone().expect("checked above");
            let runs_on_machine = descriptor(&bot_row.kind)
                .is_some_and(|definition| definition.capabilities.runs_on_user_machine);
            if runs_on_machine {
                return Err(WatchError::Permanent(
                    "This bot has no computer to check.".to_owned(),
                ));
            }
            match self
                .repo
                .watch_member_computer(&target.bot_id, &member)
                .await
            {
                Ok(Some(row)) => row,
                _ => {
                    return Err(WatchError::Permanent(
                        "This bot has no computer to check.".to_owned(),
                    ));
                }
            }
        } else {
            bot_row
        };
        let mode = parse_computer_mode(&row.scope)?;
        let now_ms = now_ms_of(now_iso);
        let ctx = watch_context(target, now_ms);
        // The guard reads bash, so it protects the Linux desktop and never a native shell.
        if watch.kind == rakazo_contracts::routines::RoutineWatchKind::Command
            && !self.sandbox.native_shell(&row.kind)
            && self.sandbox.graphical(&row.kind)
            && let Some(reason) =
                protected_computer_lifecycle_refusal(watch.command.as_deref().unwrap_or(""))
        {
            return Err(WatchError::Permanent(format!(
                "The check command is refused by the desktop-protection guard: {reason}."
            )));
        }
        // Vault variables load before the computer wakes, so a key
        // outage defers the check without waking it.
        let mut vault_env = WatchVaultEnv::default();
        let mut secrets: Vec<String> = Vec::new();
        if watch.kind == rakazo_contracts::routines::RoutineWatchKind::Command
            && let Some(vault) = &self.vault
        {
            vault_env = vault
                .command_environment(&target.space_id, &target.user_id, &target.bot_id)
                .await?;
            secrets.extend(vault_env.redactions.iter().cloned());
            secrets.extend(
                vault
                    .login_password_redactions(&target.space_id, &target.user_id, &target.bot_id)
                    .await,
            );
            secrets.extend(
                vault
                    .purchase_redactions(&target.space_id, &target.user_id, &target.bot_id)
                    .await,
            );
        }
        // Files paths resolve before the computer starts: an
        // escaping path refuses without waking it (C2 before C5).
        let files_argv_paths: Vec<String> =
            if watch.kind == rakazo_contracts::routines::RoutineWatchKind::Files {
                let bot_folder = watch_folder(mode, &target.bot_id);
                let mut paths: Vec<String> = Vec::new();
                for path in watch.paths.clone().unwrap_or_default() {
                    // A loop variable spelled `path` would shadow the std module name in
                    // the closure below; resolve immediately.
                    let resolved = resolve_watch_path(mode, &target.bot_id, &path)?;
                    let relative = posix_relative(&bot_folder, &resolved);
                    let outside = relative == ".." || relative.starts_with("../");
                    if mode != ComputerMode::Team && (outside || is_absolute(&relative)) {
                        paths.push(resolved);
                    } else if relative.is_empty() {
                        paths.push(".".to_owned());
                    } else if outside {
                        paths.push(relative);
                    } else {
                        paths.push(format!("./{relative}"));
                    }
                }
                paths
            } else {
                Vec::new()
            };
        let provisioned = self.sandbox.provision(&row, &ctx).await?;
        self.sandbox
            .schedule_sleep(
                &row.computer_id,
                provisioned.started.then(|| now_ms + routine_idle_ms()),
            )
            .await;
        let cwd = resolve_bot_workspace_cwd(mode, &target.bot_id, None);
        let (argv, launch_env): (Vec<String>, Option<WatchVaultEnv>) =
            if watch.kind == rakazo_contracts::routines::RoutineWatchKind::Command {
                let command = watch.command.clone().unwrap_or_default();
                let argv = if self.sandbox.native_shell(&row.kind) {
                    match self.sandbox.native_environment(&provisioned, &ctx).await {
                        Some(environment) => native_shell_argv(&command, &environment),
                        None => vec!["sh".to_owned(), "-lc".to_owned(), command],
                    }
                } else {
                    vec!["sh".to_owned(), "-lc".to_owned(), command]
                };
                (argv, Some(vault_env))
            } else {
                let mut argv = vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    FILES_SCRIPT.to_owned(),
                    "watch".to_owned(),
                    if mode == ComputerMode::Team {
                        ".".to_owned()
                    } else {
                        String::new()
                    },
                ];
                argv.extend(files_argv_paths);
                (argv, None)
            };
        let check_ctx = watch_context(target, now_ms);
        let mut request = CommandRequest {
            argv,
            cwd,
            timeout_ms: Some(CHECK_TIMEOUT_MS),
            ..CommandRequest::default()
        };
        if let Some(env) = &launch_env {
            if !env.env.is_empty() {
                request.env = env.env.clone().into_iter().collect();
            }
            request.unset_env = env.unset_env.clone();
        }
        let executed = self
            .sandbox
            .execute(&provisioned, &request, &check_ctx)
            .await;
        // The computer was sent the check with its variables, so each is a use from then on,
        // recorded once the check ends, however it ends.
        if let (Some(vault), Some(env)) = (&self.vault, &launch_env) {
            vault.record_use(&env.used).await;
        }
        let events = executed?;
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut code: i32 = -1;
        for event in events {
            match event {
                ProcessEvent::Stdout { data } => stdout.push_str(&data),
                ProcessEvent::Stderr { data } => stderr.push_str(&data),
                ProcessEvent::Exit { code: exit } => code = exit,
            }
        }
        let reading = if watch.kind == rakazo_contracts::routines::RoutineWatchKind::Command {
            let masked_stderr = redact_secrets(&stderr, &secrets);
            if code != 0 {
                let clipped = clip(&masked_stderr);
                return Err(WatchError::Permanent(format!(
                    "The check command exited with {code}{}",
                    if clipped.is_empty() {
                        ".".to_owned()
                    } else {
                        format!(": {clipped}")
                    }
                )));
            }
            match &watch.track {
                // Pass the raw stdout: readItems redacts it; parsing
                // here makes a `content` array look like an MCP
                // envelope on the second parse, and the watch pauses.
                Some(track) => read_items(&Value::String(stdout), track, &secrets)
                    .map_err(WatchError::Permanent)?,
                None => {
                    let masked = redact_secrets(&stdout, &secrets);
                    let detail = clip(&masked);
                    rakazo_core::routines::watch::Reading {
                        fingerprint: sha256(&masked),
                        entries: None,
                        detail: (!detail.is_empty()).then_some(detail),
                        secrets: secrets.clone(),
                        items: None,
                    }
                }
            }
        } else {
            if code != 0 {
                let clipped = clip(&stderr);
                return Err(WatchError::Permanent(format!(
                    "Could not list the watched files (exit {code}){}",
                    if clipped.is_empty() {
                        ".".to_owned()
                    } else {
                        format!(": {clipped}")
                    }
                )));
            }
            let mut entries: std::collections::BTreeMap<String, String> =
                std::collections::BTreeMap::new();
            let mut missing: Vec<String> = Vec::new();
            for line in stdout.split('\n') {
                if line.is_empty() {
                    continue;
                }
                let mut parts = line.split('\t');
                let first = parts.next().unwrap_or("");
                let second = parts.next().unwrap_or("");
                let third = parts.next().unwrap_or("");
                if first == "MISSING" {
                    missing.push(second.strip_prefix("./").unwrap_or(second).to_owned());
                } else if !first.is_empty() {
                    entries.insert(
                        first.strip_prefix("./").unwrap_or(first).to_owned(),
                        format!("{second}:{third}"),
                    );
                }
            }
            if !missing.is_empty() {
                return Err(WatchError::Permanent(format!(
                    "Nothing exists at {}.",
                    missing.join(", ")
                )));
            }
            let fingerprint = sha256(&stable_stringify(&Value::Object(
                entries
                    .iter()
                    .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                    .collect(),
            )));
            let count = entries.len();
            if count > rakazo_core::routines::watch::MAX_TRACKED_ENTRIES {
                rakazo_core::routines::watch::Reading {
                    fingerprint,
                    entries: None,
                    detail: Some(format!(
                        "{count} watched files; something among them changed."
                    )),
                    secrets: Vec::new(),
                    items: None,
                }
            } else {
                rakazo_core::routines::watch::Reading {
                    fingerprint,
                    entries: Some(entries),
                    detail: None,
                    secrets: Vec::new(),
                    items: None,
                }
            }
        };
        let (changed, state) = compare_reading(
            target.watch_state.as_ref(),
            reading,
            now_iso,
            target.event_filter.as_ref(),
        )
        .map_err(WatchError::Permanent)?;
        Ok(super::WatchOutcome {
            changed,
            state: StoredRoutineWatchState {
                base: state,
                mcp: None,
            },
            batch: None,
            delay_ms: 0,
        })
    }
}

/// The adapters-backed sandbox seam for production (the provider
/// registry's live kinds; not-yet-ported kinds refuse at start).
pub struct AdaptersWatchSandbox {
    pool: sqlx::PgPool,
    secrets: Option<Arc<rakazo_db::secrets::SecretStore>>,
    routed: tokio::sync::OnceCell<Result<Arc<rakazo_computers::RoutedProvider>, String>>,
}

impl AdaptersWatchSandbox {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self {
            pool,
            secrets: None,
            routed: tokio::sync::OnceCell::new(),
        }
    }

    pub fn with_secrets(
        pool: sqlx::PgPool,
        secrets: Option<Arc<rakazo_db::secrets::SecretStore>>,
    ) -> Self {
        Self {
            pool,
            secrets,
            routed: tokio::sync::OnceCell::new(),
        }
    }

    /// The process-wide routed sandbox (TS `createRunSandbox`),
    /// built on first use.
    async fn provider(&self) -> Result<Arc<rakazo_computers::RoutedProvider>, String> {
        self.routed
            .get_or_init(|| async {
                let env: HashMap<String, String> = std::env::vars().collect();
                let data_dir = std::env::var("DATA_DIR")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| "./data".to_owned());
                let sandbox_env = rakazo_computers::SandboxEnv::new(
                    rakazo_adapters::sandbox::provider_env::resolve_sandbox_provider(&env),
                    rakazo_adapters::sandbox::provider_env::sandbox_provider_options_from_env(&env)
                        .map_err(|error| error.to_string())?,
                )
                .with_remote_disk_home_from_env(
                    data_dir.into(),
                    self.pool.clone(),
                    rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
                    &env,
                );
                rakazo_computers::create_run_sandbox(
                    Some(self.pool.clone()),
                    self.secrets.clone(),
                    &sandbox_env,
                )
                .await
                .map(Arc::new)
                .map_err(|error| error.to_string())
            })
            .await
            .clone()
    }

    fn computer_ref(row: &WatchComputerRow) -> ComputerRef {
        ComputerRef {
            id: row
                .provider_ref
                .clone()
                .unwrap_or_else(|| row.computer_id.clone()),
            bot_id: row.home_key.clone().unwrap_or_else(|| row.bot_id.clone()),
            kind: row.kind.clone(),
            provider_ref: row
                .provider_ref
                .clone()
                .unwrap_or_else(|| row.computer_id.clone()),
            fresh: None,
            started: None,
            size: None,
            start_size: None,
            trial: None,
            own_connection: None,
        }
    }
}

#[async_trait]
impl WatchSandbox for AdaptersWatchSandbox {
    async fn provision(
        &self,
        row: &WatchComputerRow,
        ctx: &AdapterContext,
    ) -> Result<ProvisionedWatchComputer, WatchError> {
        let provider = self.provider().await.map_err(|error| {
            WatchError::Permanent(format!("Could not start the bot's computer: {error}"))
        })?;
        let mut provision_ctx = ctx.clone();
        provision_ctx.signal = AbortSignal::new();
        let request = ProvisionRequest {
            bot_id: row.home_key.clone().unwrap_or_else(|| row.bot_id.clone()),
            home_path: row.home_key.clone().unwrap_or_else(|| row.bot_id.clone()),
            provider_ref: row.provider_ref.clone(),
            provider_kind: Some(row.kind.clone()),
            saved_at: None,
            size: None,
            trial: None,
            timezone: None,
            language: None,
        };
        let started = row.state != "running";
        let reference = match tokio::time::timeout(
            std::time::Duration::from_millis(PROVISION_TIMEOUT_MS),
            provider.provision(request, &provision_ctx),
        )
        .await
        {
            Err(_elapsed) => return Err(WatchError::Retry(None)),
            Ok(Err(SandboxError::ScreenUnavailable)) => return Err(WatchError::Retry(None)),
            Ok(Err(error)) => {
                return Err(WatchError::Permanent(format!(
                    "Could not start the bot's computer: {error}"
                )));
            }
            Ok(Ok(reference)) => reference,
        };
        if let Err(error) = provider.prepare(&reference, &provision_ctx).await {
            return Err(match error {
                SandboxError::ScreenUnavailable => WatchError::Retry(None),
                other => {
                    WatchError::Permanent(format!("Could not start the bot's computer: {other}"))
                }
            });
        }
        Ok(ProvisionedWatchComputer {
            id: reference.id.clone(),
            computer_id: row.computer_id.clone(),
            kind: row.kind.clone(),
            home_key: row.home_key.clone(),
            started: reference.started.unwrap_or(started),
        })
    }

    async fn execute(
        &self,
        computer: &ProvisionedWatchComputer,
        request: &CommandRequest,
        ctx: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, WatchError> {
        let provider = self.provider().await.map_err(|error| {
            WatchError::Permanent(format!("The check could not run on the computer: {error}"))
        })?;
        let reference = ComputerRef {
            id: computer.id.clone(),
            bot_id: computer
                .home_key
                .clone()
                .unwrap_or_else(|| computer.computer_id.clone()),
            kind: computer.kind.clone(),
            provider_ref: computer.id.clone(),
            fresh: None,
            started: None,
            size: None,
            start_size: None,
            trial: None,
            own_connection: None,
        };
        provider
            .execute(&reference, request.clone(), ctx)
            .await
            .map_err(|error| {
                WatchError::Permanent(format!("The check could not run on the computer: {error}"))
            })
    }

    fn graphical(&self, kind: &str) -> bool {
        if let Some(Ok(provider)) = self.routed.get() {
            provider.describe().capabilities.graphical
        } else {
            let env: HashMap<String, String> = std::env::vars().collect();
            create_from_env(kind, &env)
                .map(|provider| provider.describe().capabilities.graphical)
                .unwrap_or(false)
        }
    }

    fn native_shell(&self, kind: &str) -> bool {
        descriptor(kind).is_some_and(|definition| definition.capabilities.native_shell)
    }

    async fn native_environment(
        &self,
        computer: &ProvisionedWatchComputer,
        ctx: &AdapterContext,
    ) -> Option<NativeEnvironment> {
        let provider = self.provider().await.ok()?;
        let reference = ComputerRef {
            id: computer.id.clone(),
            bot_id: computer
                .home_key
                .clone()
                .unwrap_or_else(|| computer.computer_id.clone()),
            kind: computer.kind.clone(),
            provider_ref: computer.id.clone(),
            fresh: None,
            started: None,
            size: None,
            start_size: None,
            trial: None,
            own_connection: None,
        };
        provider
            .environment(&reference, ctx)
            .await
            .and_then(|result| result.ok().flatten())
    }

    async fn schedule_sleep(&self, computer_id: &str, not_after_ms: Option<i64>) {
        if std::env::var("SANDBOX_IDLE_MS").is_ok_and(|raw| raw.trim() == "0") {
            return;
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        let idle_at = now_ms + sandbox_idle_ms();
        let at = match not_after_ms {
            Some(not_after) => idle_at.min(not_after).max(0),
            None => idle_at,
        };
        let at_dt = chrono::DateTime::from_timestamp_millis(at).unwrap_or_else(chrono::Utc::now);
        let _ = PgJobQueue::new(self.pool.clone())
            .enqueue(&rakazo_db::Job {
                name: "computer.sleep".to_owned(),
                payload: serde_json::json!({ "computerId": computer_id }),
                queue_name: None,
                available_at: Some(at_dt),
                max_attempts: None,
                replace_key: Some(format!("computer.sleep:{computer_id}")),
            })
            .await;
    }
}
