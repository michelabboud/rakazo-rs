//! The Linux desktop of a computer (TOOL-45):
//! screens, terminals, observe/act/input and the
//! page browser over any host that can run shell
//! commands (TS `LinuxDesktop` in
//! `computers/screens/linux-desktop.ts` plus
//! `extra-displays.ts`). A provider supplies
//! only command execution, workspace paths and
//! protected screen URLs ([`DesktopHost`]); the
//! desktop behaviour — slot allocation, control
//! fences, the exit-code meanings — lives here
//! and in `desktop_scripts`/`desktop_slot`.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::computers::{
    BrowserEgressRoute, CommandRequest, ComputerActionRequest, ComputerActionResult, ComputerInput,
    ComputerObservation, ComputerRef, CursorPosition, ObservationMime, PageBrowserCommand,
    PageBrowserResult, SandboxError, ScreenRequest, ScreenSession, SnapshotRef, TerminalRequest,
    TerminalSession,
};
use crate::fake_sandbox::screen_session_key;
use crate::types::AdapterContext;

use super::desktop_actions::{
    browser_action_command, extra_display_input_command, observe_extra_display_command,
    parse_extra_display_observation,
};
use super::desktop_scripts::{
    BROWSER_EGRESS_PROXY_CONFIGURED_EXIT, BROWSER_STILL_RUNNING_EXIT, DesktopEnv,
    SCREEN_NOT_READY_EXIT, ScreenLayout, browser_launcher_path, browser_profile_path_for_screen,
    screen_ports, stop_all_desktop_browsers_command,
};
use super::desktop_slot::{
    configure_browser_egress_command, desktop_control_command, desktop_terminal_command,
    desktop_url, desktop_work_command, managed_desktop_command, release_desktop_command,
    screen_display_argv,
};
use super::workspace_shell::{shell_quote, workspace_path};

/// `PAGE_BROWSER_TIMEOUT_MS`: the live helper's
/// call limit on this side.
const PAGE_BROWSER_TIMEOUT_MS: u32 = 25_000;
/// `PAGE_BROWSER_MAX_OUTPUT`.
const PAGE_BROWSER_MAX_OUTPUT: usize = 512 * 1024;
/// The baseline display size extra displays use.
const EXTRA_WIDTH: f64 = 1280.0;
/// `EXTRA_HEIGHT`.
const EXTRA_HEIGHT: f64 = 800.0;

/// Text that must never print: a page-browser
/// stdin payload, whose fills carry saved
/// logins and cards (TOOL-45 T45-2). No readable
/// debug form, no serialization.
pub struct SecretText(String);

impl SecretText {
    pub fn new(text: String) -> Self {
        Self(text)
    }

    /// The payload, for the host that streams it
    /// to the computer and nowhere else.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretText {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[secret]")
    }
}

/// One finished host command (TS `DesktopRun`).
#[derive(Clone, Debug, Default)]
pub struct DesktopRun {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// What a desktop needs from its provider (TS
/// `LinuxDesktopHost`): command execution over
/// the computer, its desktop environment, its
/// protected screen URL, and — for providers
/// whose transport carries stdin — running a
/// command with a secret payload on its stdin.
/// [`DesktopHost::run_with_input`] returning
/// `None` is the absence of that capability:
/// the page tools then say so.
#[async_trait::async_trait]
pub trait DesktopHost: Send + Sync {
    async fn environment(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<DesktopEnv, SandboxError>;
    async fn run(
        &self,
        computer: &ComputerRef,
        command: &str,
        context: &AdapterContext,
    ) -> Result<DesktopRun, SandboxError>;
    async fn screen_url(
        &self,
        computer: &ComputerRef,
        port: i64,
        context: &AdapterContext,
    ) -> Result<Option<String>, SandboxError> {
        let _ = (computer, port, context);
        Ok(None)
    }
    #[allow(clippy::too_many_arguments)]
    async fn run_with_input(
        &self,
        _computer: &ComputerRef,
        _command: &str,
        _input: &SecretText,
        _timeout_ms: u32,
        _context: &AdapterContext,
    ) -> Option<Result<DesktopRun, SandboxError>> {
        let _ = _timeout_ms;
        None
    }
    /// Whether this host's browser runs in its
    /// own memory space (the page helper's
    /// `RAKAZO_BROWSER_VM_MEMORY=1`).
    fn browser_vm_memory(&self) -> bool {
        false
    }
    /// Whether the transport carries stdin, so
    /// [`DesktopHost::run_with_input`] can answer.
    fn supports_input(&self) -> bool {
        false
    }
}

/// TS `clampRounded`: finite or zero, rounded,
/// clamped into `[min, max]`.
pub fn clamp_rounded(value: f64, min: f64, max: f64) -> i64 {
    if !value.is_finite() {
        return 0;
    }
    (value.round() as i64).clamp(min as i64, max as i64)
}

fn random_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(nanos.to_le_bytes());
    hasher.update(count.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Point a bot's commands at its own screen
/// (TS `onBotScreen`): unless the caller chose
/// a display, work, or has no bot.
pub fn on_bot_screen(
    mut request: CommandRequest,
    context: &AdapterContext,
    display_start: i64,
) -> CommandRequest {
    if context.bot_id.is_none()
        || request.argv.is_empty()
        || request.env.contains_key("DISPLAY")
        || request.unset_env.iter().any(|name| name == "DISPLAY")
    {
        return request;
    }
    request.argv = screen_display_argv(&request.argv, &screen_session_key(context), display_start);
    request
}

struct Ensured {
    env: DesktopEnv,
    key: String,
    layout: ScreenLayout,
    token: String,
}

/// The Linux desktop over a [`DesktopHost`]
/// (TS `LinuxDesktop`).
pub struct LinuxDesktop<H: DesktopHost> {
    host: H,
}

impl<H: DesktopHost + Clone> Clone for LinuxDesktop<H> {
    fn clone(&self) -> Self {
        Self {
            host: self.host.clone(),
        }
    }
}

impl<H: DesktopHost> LinuxDesktop<H> {
    pub fn new(host: H) -> Self {
        Self { host }
    }

    pub fn host(&self) -> &H {
        &self.host
    }

    /// Run a desktop command and judge its exit
    /// (TS `LinuxDesktop.run`): 75 and a failed
    /// startup are the screen being unavailable,
    /// 76 the browser still running, any other
    /// failure the command's own stderr. Returns
    /// stdout on success.
    async fn run(
        &self,
        computer: &ComputerRef,
        command: &str,
        context: &AdapterContext,
        starts_screen: bool,
    ) -> Result<String, SandboxError> {
        if context.signal.is_aborted() {
            return Err(SandboxError::Other("aborted".to_owned()));
        }
        let result = self.host.run(computer, command, context).await?;
        if result.code == 75 {
            return Err(SandboxError::ScreenUnavailable);
        }
        if result.code == BROWSER_STILL_RUNNING_EXIT {
            return Err(SandboxError::BrowserStillRunning);
        }
        if starts_screen
            && result
                .stdout
                .contains("RAKAZO_BROWSER_RESTARTED=unresponsive")
        {
            tracing::warn!(sandbox_id = %computer.id, provider = %computer.kind, reason = "unresponsive", "computer.browser_restarted");
        }
        if starts_screen && result.code == SCREEN_NOT_READY_EXIT {
            let reason = result.stderr.trim().lines().next().unwrap_or("");
            tracing::warn!(sandbox_id = %computer.id, provider = %computer.kind, reason = %reason.chars().take(200).collect::<String>(), "computer.screen_not_ready");
            return Err(SandboxError::ScreenUnavailable);
        }
        if result.code != 0 {
            if !result.stderr.trim().is_empty() {
                return Err(SandboxError::Other(result.stderr));
            }
            let output = result
                .stdout
                .trim()
                .lines()
                .last()
                .map(|line| line.chars().take(300).collect::<String>())
                .unwrap_or_default();
            let detail = if output.is_empty() {
                format!("exit {}", result.code)
            } else {
                format!("exit {}: {output}", result.code)
            };
            return Err(SandboxError::Other(format!(
                "computer desktop operation failed: {detail}"
            )));
        }
        Ok(result.stdout)
    }

    async fn ensure(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<Ensured, SandboxError> {
        let env = self.host.environment(computer, context).await?;
        let key = screen_session_key(context);
        let output = self
            .run(
                computer,
                &managed_desktop_command(
                    &key,
                    context.screen_lease_id.as_deref(),
                    &env,
                    &random_token(),
                )
                .map_err(SandboxError::Other)?,
                context,
                true,
            )
            .await?;
        let Some((index, token)) = parse_desktop_marker(&output) else {
            return Err(SandboxError::ScreenUnavailable);
        };
        let layout = screen_ports(index, &env).map_err(SandboxError::Other)?;
        Ok(Ensured {
            env,
            key,
            layout,
            token,
        })
    }

    /// Open the screen for viewing or control
    /// (TS `connectScreen`).
    pub async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: &ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        let screen = self.ensure(computer, context).await?;
        let mut token = screen.token.clone();
        if request.interactive {
            let control = request.control_token.clone();
            let Some(control) = control else {
                return Err(SandboxError::Other(
                    "interactive screen requires a control token".to_owned(),
                ));
            };
            token = control.clone();
            self.run(
                computer,
                &desktop_control_command(
                    &screen.key,
                    context.screen_lease_id.as_deref(),
                    &screen.env,
                    true,
                    Some(&control),
                )
                .map_err(SandboxError::Other)?,
                context,
                false,
            )
            .await?;
        }
        let port_text = if request.interactive {
            &screen.layout.control_port
        } else {
            &screen.layout.view_port
        };
        let port: i64 = port_text
            .parse()
            .map_err(|_| SandboxError::ScreenUnavailable)?;
        let url = self
            .host
            .screen_url(computer, port, context)
            .await?
            .ok_or(SandboxError::ScreenUnavailable)?;
        Ok(ScreenSession::new(
            Some(desktop_url(&url, &token)),
            "text/html",
        ))
    }

    /// Open a terminal on the controlled screen
    /// (TS `connectTerminal`).
    pub async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: &TerminalRequest,
        context: &AdapterContext,
    ) -> Result<TerminalSession, SandboxError> {
        let screen = self.ensure(computer, context).await?;
        let terminal_token = random_token();
        let cwd = workspace_path(
            &screen.env.workspace_dir,
            request.cwd.as_deref().unwrap_or(""),
        )?;
        self.run(
            computer,
            &desktop_terminal_command(
                &screen.key,
                context.screen_lease_id.as_deref(),
                &screen.env,
                &request.control_token,
                &terminal_token,
                &cwd,
            )
            .map_err(SandboxError::Other)?,
            context,
            false,
        )
        .await?;
        let url = self
            .host
            .screen_url(
                computer,
                screen
                    .layout
                    .control_port
                    .parse()
                    .map_err(|_| SandboxError::ScreenUnavailable)?,
                context,
            )
            .await?
            .ok_or(SandboxError::ScreenUnavailable)?;
        Ok(TerminalSession {
            url: desktop_url(&url, &terminal_token),
            ..Default::default()
        })
    }

    /// Hand control to or from the person (TS
    /// `setScreenControl`): a fenced-out screen
    /// reads as the browser still running while
    /// interactive, the stopped-release error
    /// after revoking.
    pub async fn set_screen_control(
        &self,
        computer: &ComputerRef,
        interactive: bool,
        context: &AdapterContext,
        token: Option<&str>,
    ) -> Result<(), SandboxError> {
        let Some(token) = token else {
            if interactive {
                return Err(SandboxError::Other(
                    "interactive screen requires a control token".to_owned(),
                ));
            }
            return Ok(());
        };
        let attempt = async {
            let env = if interactive {
                self.ensure(computer, context).await?.env
            } else {
                self.host.environment(computer, context).await?
            };
            let key = screen_session_key(context);
            self.run(
                computer,
                &desktop_control_command(
                    &key,
                    context.screen_lease_id.as_deref(),
                    &env,
                    interactive,
                    Some(token),
                )
                .map_err(SandboxError::Other)?,
                context,
                false,
            )
            .await?;
            Ok::<(), SandboxError>(())
        }
        .await;
        match attempt {
            Ok(()) => Ok(()),
            Err(SandboxError::ScreenUnavailable) => Err(if interactive {
                SandboxError::BrowserStillRunning
            } else {
                SandboxError::BrowserStoppedRelease
            }),
            Err(SandboxError::BrowserStillRunning) if !interactive => {
                Err(SandboxError::BrowserStoppedRelease)
            }
            Err(error) => Err(error),
        }
    }

    /// Look at the screen (TS `observe`).
    pub async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        let Ensured { layout, .. } = self.ensure(computer, context).await?;
        self.observe_layout(computer, &layout, context).await
    }

    async fn observe_layout(
        &self,
        computer: &ComputerRef,
        layout: &ScreenLayout,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        let output = self
            .run(
                computer,
                &observe_extra_display_command(layout),
                context,
                false,
            )
            .await?;
        let (image, cursor) = parse_extra_display_observation(&output)?;
        Ok(computer_observation(image, cursor))
    }

    /// Type keys and clicks (TS `sendInput`).
    pub async fn send_input(
        &self,
        computer: &ComputerRef,
        input: &ComputerInput,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let Ensured { layout, .. } = self.ensure(computer, context).await?;
        self.run(
            computer,
            &extra_display_input_command(&layout, input),
            context,
            false,
        )
        .await?;
        Ok(())
    }

    /// Act on the GUI, observing after unless
    /// asked not to (TS `act`).
    pub async fn act(
        &self,
        computer: &ComputerRef,
        request: &ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        if request.actions.len() > 24 {
            return Err(SandboxError::Other(
                "computer action batch exceeds 24 actions".to_owned(),
            ));
        }
        let Ensured {
            env, key, layout, ..
        } = self.ensure(computer, context).await?;
        let mut completed = 0usize;
        for action in &request.actions {
            let command = format!(
                "export CHROME_USER_DATA_DIR={} BROWSER={}\n{}",
                shell_quote(&browser_profile_path_for_screen(&key, &env)),
                browser_launcher_path(&layout.display_number),
                browser_action_command(action, &layout, &env)?
            );
            self.run(computer, &command, context, false).await?;
            completed += 1;
        }
        if let Some(settle_ms) = request.settle_ms {
            let seconds = clamp_rounded(settle_ms as f64, 0.0, 5000.0);
            self.run(
                computer,
                &format!("sleep {}", seconds_text(seconds)),
                context,
                false,
            )
            .await?;
        }
        let observation = if request.observe == Some(false) {
            None
        } else {
            Some(self.observe_layout(computer, &layout, context).await?)
        };
        Ok(ComputerActionResult {
            completed,
            observation,
        })
    }

    /// The page tools on this screen's Chrome,
    /// through the image helper (TS
    /// `pageBrowser`): the saved-value fills
    /// reach the helper on stdin, nowhere else.
    pub async fn page_browser(
        &self,
        computer: &ComputerRef,
        request: &PageBrowserCommand,
        context: &AdapterContext,
    ) -> Result<PageBrowserResult, SandboxError> {
        let Ensured {
            env, key, layout, ..
        } = self.ensure(computer, context).await?;
        let command = desktop_work_command(
            &key,
            context.screen_lease_id.as_deref(),
            layout.display_number.parse::<i64>().unwrap_or(0) - env.display_start,
            &page_browser_command_line(request, &layout, &env, self.host.browser_vm_memory()),
        );
        let mut payload = request.payload.as_object().cloned().unwrap_or_default();
        payload.insert("command".to_owned(), json!(request.action));
        let input = SecretText::new(format!("{}\n", serde_json::Value::Object(payload)));
        let result = match self
            .host
            .run_with_input(computer, &command, &input, PAGE_BROWSER_TIMEOUT_MS, context)
            .await
        {
            Some(result) => result?,
            None => {
                return Err(SandboxError::Other(
                    "This computer has no page browser.".to_owned(),
                ));
            }
        };
        if result.code == 124 {
            return Err(SandboxError::Other(format!(
                "{}; the page may be busy or blocked by a dialog. {}",
                crate::page_browser::PAGE_BROWSER_TIMED_OUT,
                if request.action == "act" {
                    "Inspect the screen before continuing."
                } else {
                    "Retry once before using other tools."
                }
            )));
        }
        if result.stdout.len() > PAGE_BROWSER_MAX_OUTPUT {
            return Err(SandboxError::Other(
                "Page browser unavailable or interrupted. Inspect the screen before continuing."
                    .to_owned(),
            ));
        }
        // Exit 2 is the helper refusing the command before
        // touching the page: its reply passes through.
        if result.code == 2
            && let Some(refused) = refused_command(&result.stdout)
        {
            return Ok(refused);
        }
        if result.code != 0 {
            return Err(SandboxError::Other(
                "Page browser unavailable or interrupted. Inspect the screen before continuing."
                    .to_owned(),
            ));
        }
        let payload: serde_json::Value =
            serde_json::from_str(&result.stdout).map_err(|e| SandboxError::Other(e.to_string()))?;
        Ok(PageBrowserResult { payload })
    }

    /// Stop every browser on the computer (TS
    /// `stopBrowsers`).
    pub async fn stop_browsers(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let env = self.host.environment(computer, context).await?;
        self.run(
            computer,
            &stop_all_desktop_browsers_command(&env),
            context,
            false,
        )
        .await?;
        Ok(())
    }

    /// Install the run's browser-only egress
    /// route (TS `configureBrowserEgress`).
    pub async fn configure_browser_egress(
        &self,
        computer: &ComputerRef,
        route: &BrowserEgressRoute,
        context: &AdapterContext,
    ) -> Result<bool, SandboxError> {
        let Some(lease) = context.screen_lease_id.as_deref() else {
            return Ok(false);
        };
        let env = self.host.environment(computer, context).await?;
        let key = screen_session_key(context);
        let mut input =
            serde_json::to_value(route).map_err(|e| SandboxError::Other(e.to_string()))?;
        input["lease"] = json!(lease);
        let input = SecretText::new(input.to_string());
        let command = configure_browser_egress_command(&key, lease, &env);
        let Some(result) = self
            .host
            .run_with_input(computer, &command, &input, 60_000, context)
            .await
        else {
            return Ok(false);
        };
        let result = result?;
        if result.code == 78 {
            return Ok(false);
        }
        if result.code == BROWSER_EGRESS_PROXY_CONFIGURED_EXIT {
            tracing::warn!(kind = %computer.kind, "computer.browser_routing_operator_proxy");
            return Ok(false);
        }
        if result.code != 0 {
            return Err(SandboxError::Other(
                "Could not confirm the desktop browser route was installed.".to_owned(),
            ));
        }
        Ok(true)
    }

    /// Release the screen (TS `releaseScreen`):
    /// a warm keep retains the display (revoking
    /// control only); a failed teardown keeps
    /// the slot for retry.
    pub async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let env = self.host.environment(computer, context).await?;
        let key = screen_session_key(context);
        if context.keep_screen_warm && !context.cancel_run_work && !context.signal.is_aborted() {
            let command = if context.browser_egress_active {
                release_desktop_command(&key, context.screen_lease_id.as_deref(), &env, true)
                    .map_err(SandboxError::Other)?
            } else {
                desktop_control_command(&key, context.screen_lease_id.as_deref(), &env, false, None)
                    .map_err(SandboxError::Other)?
            };
            if let Ok(result) = self.host.run(computer, &command, context).await
                && (result.code == 0 || result.code == 75)
            {
                return Ok(());
            }
        }
        let command =
            release_desktop_command(&key, context.screen_lease_id.as_deref(), &env, false)
                .map_err(SandboxError::Other)?;
        let result = self.host.run(computer, &command, context).await?;
        if result.stdout.contains("RAKAZO_DESKTOP_RELEASED=") {
            if result.code != 0 && result.code != 75 {
                return Err(SandboxError::BrowserStoppedRelease);
            }
            return Ok(());
        }
        if result.code != 0 && result.code != 75 {
            let message = if result.stderr.is_empty() {
                "computer desktop failed to stop".to_owned()
            } else {
                result.stderr
            };
            return Err(SandboxError::Other(message));
        }
        Ok(())
    }
}

/// The page-browser helper invocation (TS
/// `pageBrowser`'s command line).
fn page_browser_command_line(
    request: &PageBrowserCommand,
    layout: &ScreenLayout,
    env: &DesktopEnv,
    vm_memory: bool,
) -> String {
    let mut parts = vec![
        format!("DISPLAY={}", layout.display),
        format!("RAKAZO_CDP_PORT={}", layout.debug_port),
        format!("HOME={}", shell_quote(&env.workspace_dir)),
        "RAKAZO_BROWSER_ARGS_STDIN=1".to_owned(),
    ];
    if request.action != "purchase_check" && vm_memory {
        parts.push("RAKAZO_BROWSER_VM_MEMORY=1".to_owned());
    }
    parts.push("/usr/local/bin/rakazo-page-browser".to_owned());
    parts.push(request.action.clone());
    parts.join(" ")
}

/// The helper's own refusal reply, when the
/// output is one (TS `refusedCommand`).
fn refused_command(stdout: &str) -> Option<PageBrowserResult> {
    let reply: serde_json::Value = serde_json::from_str(stdout).ok()?;
    if reply.get("ok") == Some(&json!(false))
        && reply.get("error").is_some_and(serde_json::Value::is_string)
    {
        Some(PageBrowserResult { payload: reply })
    } else {
        None
    }
}

/// The `RAKAZO_DESKTOP=index:token` marker and
/// its parts (TS ensure's match).
fn parse_desktop_marker(output: &str) -> Option<(i64, String)> {
    let start = output.find("RAKAZO_DESKTOP=")? + "RAKAZO_DESKTOP=".len();
    let rest = &output[start..];
    let colon = rest.find(':')?;
    let index: i64 = rest[..colon].parse().ok()?;
    let token_end = rest[colon + 1..]
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .map(|end| colon + 1 + end)
        .unwrap_or(rest.len());
    let token = &rest[colon + 1..token_end];
    if token.is_empty() {
        return None;
    }
    Some((index, token.to_owned()))
}

/// Seconds for a `sleep` argument (TS number
/// rendering of the clamped milliseconds).
pub(super) fn seconds_text(milliseconds: i64) -> String {
    if milliseconds % 1000 == 0 {
        (milliseconds / 1000).to_string()
    } else {
        let whole = milliseconds / 1000;
        let fraction = milliseconds % 1000;
        let mut text = format!("{whole}.{fraction:03}");
        while text.ends_with('0') {
            text.pop();
        }
        text
    }
}

/// Build the observation every screenshot
/// becomes (TS `computerObservation`): the
/// frame id is the image's hash.
fn computer_observation(image: Vec<u8>, cursor: Option<CursorPosition>) -> ComputerObservation {
    let frame_id: String = Sha256::digest(&image)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    ComputerObservation {
        frame_id,
        captured_at: chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string(),
        width: EXTRA_WIDTH as u32,
        height: EXTRA_HEIGHT as u32,
        mime_type: ObservationMime::Png,
        image,
        cursor,
        active_window: None,
    }
}

/// A snapshot names the frame it captured (TS
/// `observationSnapshot`).
pub fn observation_snapshot(observation: &ComputerObservation) -> SnapshotRef {
    SnapshotRef {
        id: observation.frame_id.clone(),
        created_at: observation.captured_at.clone(),
    }
}
