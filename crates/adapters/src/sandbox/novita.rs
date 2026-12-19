//! The Novita client (TOOL-50; TS `novita-sandbox.ts` over the
//! `novita-sandbox` 2.1.3 SDK): the same envd protocol as E2B
//! with Novita's control plane (`POST /sandboxes`, sync pause by
//! retry-and-read, delete confirmed by re-reading), its
//! background-command handling (start, wait, kill, else fence
//! and pause), and `connect_running` by read-state plus a local
//! handle, never a resume. Legacy-domain shapes are not ported:
//! the deployment domain is the current one.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::computers::{ComputerSize, SandboxError};
use crate::types::AbortSignal;

use super::OnUnsafeStop;
use super::e2b::start_desktop;
use super::envd::{self, EnvdClient, EnvdConfig, EnvdEvent};
use super::remote_desktop::{
    CommandResult, CreateOptions, RemoteDesktop, RemoteDesktopSdk, RemoteEntry, RunOptions,
    sandbox_idle_ms,
};

/// The rakazo template (TS `NOVITA_COMPUTER_TEMPLATE`); an
/// operator names another through the provider option instead.
pub const NOVITA_COMPUTER_TEMPLATE: &str = "rakazo-computer";

const ENVD_PORT: i64 = 49983;
const REQUEST_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_DOMAIN: &str = "us-phx-1.sandbox.novita.ai";

fn timeout_to_seconds(timeout_ms: u64) -> u64 {
    timeout_ms.div_ceil(1000)
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_millis(REQUEST_TIMEOUT_MS))
        .build()
        .unwrap_or_default()
}

fn version_lt(version: &str, target: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.split(['.', '-'])
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let (a, b) = (parse(version), parse(target));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (
            a.get(i).copied().unwrap_or(0),
            b.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return x < y;
        }
    }
    false
}

fn check_aborted(signal: Option<&AbortSignal>) -> Result<(), SandboxError> {
    if signal.is_some_and(|s| s.is_aborted()) {
        return Err(envd::aborted_error());
    }
    Ok(())
}

fn is_not_found_named(error: &SandboxError) -> bool {
    error.to_string().starts_with("SandboxNotFoundError:")
}

fn get_str(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// What a read of one Novita computer reports.
struct NovitaInfo {
    sandbox_id: String,
    domain: String,
    envd_version: String,
    envd_access_token: Option<String>,
    traffic_access_token: Option<String>,
    state: Option<String>,
}

fn parse_info(value: &Value, fallback_domain: &str) -> NovitaInfo {
    NovitaInfo {
        sandbox_id: get_str(value, "sandboxID").unwrap_or_default(),
        domain: get_str(value, "domain").unwrap_or_else(|| fallback_domain.to_owned()),
        envd_version: get_str(value, "envdVersion").unwrap_or_default(),
        envd_access_token: get_str(value, "envdAccessToken"),
        traffic_access_token: get_str(value, "trafficAccessToken"),
        state: get_str(value, "state"),
    }
}

/// The Novita control client and desktop factory (TS
/// `novitaSdk` over `nativeNovitaApi`).
pub struct NovitaSdk {
    http: reqwest::Client,
    api_url: String,
    api_key: String,
    domain: String,
    envd_base: Option<String>,
    on_unsafe_stop: Option<Arc<dyn OnUnsafeStop>>,
}

impl NovitaSdk {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_domain(api_key, DEFAULT_DOMAIN)
    }

    pub fn with_domain(api_key: impl Into<String>, domain: impl Into<String>) -> Self {
        let domain = domain.into();
        let api_url = format!("https://api.{domain}");
        Self {
            http: http_client(),
            api_url,
            api_key: api_key.into(),
            domain,
            envd_base: None,
            on_unsafe_stop: None,
        }
    }

    /// Both endpoints pointed at one local server (tests).
    pub fn with_urls(
        api_key: impl Into<String>,
        api_url: impl Into<String>,
        envd_base: impl Into<String>,
    ) -> Self {
        Self {
            http: http_client(),
            api_url: api_url.into().trim_end_matches('/').to_owned(),
            api_key: api_key.into(),
            domain: DEFAULT_DOMAIN.to_owned(),
            envd_base: Some(envd_base.into().trim_end_matches('/').to_owned()),
            on_unsafe_stop: None,
        }
    }

    /// Told before a computer is safety-paused (TS
    /// `onUnsafeStop`): fence other instances first.
    pub fn with_unsafe_stop_hook(mut self, hook: Arc<dyn OnUnsafeStop>) -> Self {
        self.on_unsafe_stop = Some(hook);
        self
    }

    fn clone_handle(&self) -> Self {
        Self {
            http: self.http.clone(),
            api_url: self.api_url.clone(),
            api_key: self.api_key.clone(),
            domain: self.domain.clone(),
            envd_base: self.envd_base.clone(),
            on_unsafe_stop: self.on_unsafe_stop.clone(),
        }
    }

    fn envd_url(&self, id: &str, domain: &str) -> String {
        if let Some(base) = &self.envd_base {
            return base.clone();
        }
        format!("https://{ENVD_PORT}-{id}.{domain}")
    }

    async fn control(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value), SandboxError> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.api_url))
            .header("X-API-KEY", &self.api_key);
        if let Some(body) = &body {
            req = req.json(body);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok((status, value))
    }

    fn desktop(&self, info: &NovitaInfo) -> NovitaDesktop {
        NovitaDesktop {
            sdk: self.clone_handle(),
            envd: EnvdClient::new(
                self.http.clone(),
                EnvdConfig {
                    base_url: self.envd_url(&info.sandbox_id, &info.domain),
                    sandbox_id: info.sandbox_id.clone(),
                    envd_port: ENVD_PORT,
                    access_token: info.envd_access_token.clone(),
                    version: info.envd_version.clone(),
                },
            ),
            sandbox_id: info.sandbox_id.clone(),
            domain: info.domain.clone(),
            traffic_token: info.traffic_access_token.clone(),
        }
    }

    async fn get_full_info(&self, id: &str) -> Result<NovitaInfo, SandboxError> {
        let (status, value) = self
            .control(reqwest::Method::GET, &format!("/sandboxes/{id}"), None)
            .await?;
        if status == 404 {
            return Err(envd::sandbox_not_found(&format!("Sandbox {id} not found")));
        }
        if status != 200 {
            return Err(envd::response_error(status, &value, ""));
        }
        Ok(parse_info(&value, &self.domain))
    }

    async fn set_timeout(&self, id: &str, timeout_ms: u64) -> Result<(), SandboxError> {
        let (status, value) = self
            .control(
                reqwest::Method::POST,
                &format!("/sandboxes/{id}/timeout"),
                Some(json!({ "timeout": timeout_to_seconds(timeout_ms) })),
            )
            .await?;
        if status == 404 {
            return Err(envd::sandbox_not_found(&format!("Sandbox {id} not found")));
        }
        if status != 200 {
            return Err(envd::response_error(status, &value, ""));
        }
        Ok(())
    }

    async fn kill_once(&self, id: &str) -> Result<bool, SandboxError> {
        let (status, value) = self
            .control(reqwest::Method::DELETE, &format!("/sandboxes/{id}"), None)
            .await?;
        if status == 404 {
            return Ok(false);
        }
        if status != 200 {
            return Err(envd::response_error(status, &value, ""));
        }
        Ok(true)
    }

    /// One pause attempt's answer (TS `sandbox.pause`).
    async fn pause_once(&self, id: &str) -> Result<(), SandboxError> {
        let (status, value) = self
            .control(
                reqwest::Method::POST,
                &format!("/sandboxes/{id}/pause"),
                Some(json!({})),
            )
            .await?;
        match status {
            200 | 409 => Ok(()),
            404 => Err(envd::sandbox_not_found(&format!("Sandbox {id} not found"))),
            _ => Err(envd::response_error(status, &value, "")),
        }
    }

    /// Pause is idempotent; a lost acknowledgement retries and
    /// reads back (T50-7, TS `pauseNovitaComputer`).
    async fn pause_computer(&self, id: &str) -> Result<(), SandboxError> {
        let mut last: Option<SandboxError> = None;
        for attempt in 0..3 {
            match self.pause_once(id).await {
                Ok(()) => {}
                Err(error) if is_not_found_named(&error) => return Ok(()),
                Err(error) => last = Some(error),
            }
            match self.get_full_info(id).await {
                Ok(info) if info.state.as_deref() == Some("paused") => return Ok(()),
                Ok(_) => {
                    if last.is_none() {
                        last = Some(SandboxError::Other(
                            "Novita computer is still running after pause".to_owned(),
                        ));
                    }
                }
                Err(error) if is_not_found_named(&error) => return Ok(()),
                Err(error) => last = Some(error),
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_millis(1000 * 2u64.pow(attempt))).await;
            }
        }
        if last.as_ref().is_some_and(envd::is_rate_limited) {
            return Err(last.unwrap());
        }
        Err(SandboxError::Other(
            "Novita computer could not be paused after three attempts; it may still be running"
                .to_owned(),
        ))
    }

    /// Fence, then pause (TS `safetyPause`).
    async fn safety_pause(&self, id: &str) -> Result<(), SandboxError> {
        if let Some(hook) = &self.on_unsafe_stop {
            hook.on_unsafe_stop(id).await;
        }
        self.pause_computer(id).await
    }

    /// Deletion retries never resume a paused computer, even
    /// after a lost acknowledgement (T50-8, TS
    /// `destroyNovitaComputer`).
    async fn destroy_computer(&self, id: &str) -> Result<bool, SandboxError> {
        for attempt in 0..3 {
            match self.kill_once(id).await {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(error) if is_not_found_named(&error) => return Ok(false),
                Err(_) => {}
            }
            match self.get_full_info(id).await {
                Ok(_) => {}
                Err(error) if is_not_found_named(&error) => return Ok(true),
                Err(_) => {}
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_millis(1000 * 2u64.pow(attempt))).await;
            }
        }
        match self.safety_pause(id).await {
            Ok(()) => Err(SandboxError::UnsafeStop(
                "Novita computer deletion was not confirmed; the computer was paused instead"
                    .to_owned(),
            )),
            Err(_) => Err(SandboxError::UnsafeStop(
                "Novita computer deletion and pause both failed; the computer may still be running"
                    .to_owned(),
            )),
        }
    }

    /// Read-state attach that never resumes (T50-5, TS
    /// `runningNovitaDesktop`).
    async fn running_desktop(&self, id: &str) -> Result<NovitaDesktop, SandboxError> {
        let info = self.get_full_info(id).await?;
        if info.state.as_deref() != Some("running") {
            return Err(SandboxError::Other(
                "Novita computer is paused; start it before using it".to_owned(),
            ));
        }
        if info.sandbox_id != id || info.envd_version.is_empty() {
            return Err(SandboxError::Other(
                "Invalid Novita computer identity".to_owned(),
            ));
        }
        if let Err(error) = self.set_timeout(id, sandbox_idle_ms()).await {
            let current = self.get_full_info(id).await?;
            if current.state.as_deref() != Some("running") {
                return Err(SandboxError::Other(
                    "Novita computer is paused; start it before using it".to_owned(),
                ));
            }
            if super::remote_desktop::is_sandbox_gone_error(&error) {
                return Err(SandboxError::Other(
                    "Novita computer is present but its idle timeout could not be extended"
                        .to_owned(),
                ));
            }
            return Err(error);
        }
        Ok(self.desktop(&info))
    }
}

#[async_trait::async_trait]
impl RemoteDesktopSdk for NovitaSdk {
    async fn create(
        &self,
        template: &str,
        options: &CreateOptions,
        _size: Option<ComputerSize>,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError> {
        let mut body = json!({
            "templateID": template,
            "metadata": options.metadata,
            "timeout": timeout_to_seconds(options.timeout_ms),
            "secure": true,
            "allow_internet_access": true,
            "envVars": { "DISPLAY": ":0" },
        });
        if options.on_timeout_pause {
            body["autoPause"] = json!(true);
            body["autoResume"] = json!({ "enabled": options.auto_resume });
        }
        let (status, value) = self
            .control(reqwest::Method::POST, "/sandboxes", Some(body))
            .await?;
        if status != 200 {
            return Err(envd::response_error(status, &value, ""));
        }
        let info = parse_info(&value, &self.domain);
        if version_lt(&info.envd_version, "0.1.0") {
            let _ = self.kill_once(&info.sandbox_id).await;
            return Err(SandboxError::Other(
                "You need to update the template to use the new SDK. You can do this by \
                 running `novita-sandbox-cli template build` in the directory with the template."
                    .to_owned(),
            ));
        }
        let desktop = self.desktop(&info);
        start_desktop(&desktop.envd, options.resolution).await?;
        Ok(Arc::new(desktop))
    }

    async fn connect(
        &self,
        id: &str,
        timeout_ms: u64,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError> {
        let (status, value) = self
            .control(
                reqwest::Method::POST,
                &format!("/sandboxes/{id}/connect"),
                Some(json!({ "timeout": timeout_to_seconds(timeout_ms) })),
            )
            .await?;
        if status == 404 {
            return Err(envd::sandbox_not_found(&format!(
                "Paused sandbox {id} not found"
            )));
        }
        if status != 200 {
            return Err(envd::response_error(status, &value, ""));
        }
        let info = parse_info(&value, &self.domain);
        Ok(Arc::new(self.desktop(&info)))
    }

    fn has_connect_running(&self) -> bool {
        true
    }

    async fn connect_running(
        &self,
        id: &str,
        _timeout_ms: u64,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError> {
        Ok(Arc::new(self.running_desktop(id).await?))
    }

    async fn keep_alive(&self, id: &str, timeout_ms: u64) -> Option<Result<(), SandboxError>> {
        Some(self.set_timeout(id, timeout_ms).await)
    }

    async fn is_running(
        &self,
        id: &str,
        _signal: &AbortSignal,
    ) -> Option<Result<bool, SandboxError>> {
        Some(
            self.get_full_info(id)
                .await
                .map(|info| info.state.as_deref() == Some("running")),
        )
    }

    async fn pause(&self, id: &str) -> Result<(), SandboxError> {
        self.pause_computer(id).await
    }

    async fn kill(&self, id: &str) -> Result<bool, SandboxError> {
        self.destroy_computer(id).await
    }
}

/// One Novita computer with its command termination policy (TS
/// `novitaDesktop`).
pub struct NovitaDesktop {
    sdk: NovitaSdk,
    envd: EnvdClient,
    sandbox_id: String,
    domain: String,
    traffic_token: Option<String>,
}

impl NovitaDesktop {
    /// Fence and pause after a termination failure, then the
    /// unsafe-stop error (TS `pauseAfterUnsafeCommand`).
    async fn pause_after_unsafe(&self, cause: SandboxError) -> SandboxError {
        let _ = cause;
        match self.sdk.safety_pause(&self.sandbox_id).await {
            Ok(()) => SandboxError::UnsafeStop(
                "Novita computer was paused after command termination failed; the command may remain suspended"
                    .to_owned(),
            ),
            Err(_) => SandboxError::UnsafeStop(
                "Novita command termination failed and the safety stop could not be completed; the computer may still be running"
                    .to_owned(),
            ),
        }
    }

    /// TS `runNovitaCommand`: background start, wait with abort
    /// polling, kill up to three times, else fence and pause. A
    /// non-zero exit is a normal result.
    async fn run_command(
        &self,
        command: &str,
        options: &RunOptions,
    ) -> Result<CommandResult, SandboxError> {
        check_aborted(options.signal.as_ref())?;
        let mut handle = match self.envd.start_process(command, options).await {
            Ok(handle) => handle,
            Err(error) => {
                // The process can start before its start event
                // reaches us, leaving no pid to kill.
                if error.to_string().starts_with("CommandExitError") {
                    return Err(error);
                }
                return Err(self.pause_after_unsafe(error).await);
            }
        };
        let signal = options.signal.clone();
        let mut stderr = String::new();
        let outcome: Result<CommandResult, SandboxError> = loop {
            let aborted = signal.as_ref().is_some_and(|s| s.is_aborted());
            if aborted {
                break Err(envd::aborted_error());
            }
            tokio::select! {
                event = handle.next() => {
                    match event {
                        Some(Ok(EnvdEvent::End { exit_code, error })) => {
                            break Ok(CommandResult {
                                exit_code,
                                stdout: std::mem::take(&mut handle.stdout),
                                stderr,
                                error,
                            });
                        }
                        Some(Ok(EnvdEvent::Stderr(text))) => {
                            stderr.push_str(&text);
                            continue;
                        }
                        Some(Ok(_)) => continue,
                        Some(Err(error)) => break Err(error),
                        None => break Err(SandboxError::Other(
                            "process stream ended before the command finished".to_owned(),
                        )),
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        };
        match outcome {
            Ok(result) => Ok(result),
            Err(error) => {
                let aborted = signal.as_ref().is_some_and(|s| s.is_aborted());
                let mut killed = false;
                let mut kill_error: Option<SandboxError> = None;
                for attempt in 0..3 {
                    match handle.kill().await {
                        Ok(_) => {
                            killed = true;
                            break;
                        }
                        Err(failure) => kill_error = Some(failure),
                    }
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(250 * 2u64.pow(attempt))).await;
                    }
                }
                if killed {
                    if aborted {
                        return Ok(CommandResult {
                            exit_code: 130,
                            stdout: handle.stdout.clone(),
                            stderr: "command aborted\n".to_owned(),
                            error: None,
                        });
                    }
                    Err(error)
                } else {
                    Err(self.pause_after_unsafe(kill_error.unwrap_or(error)).await)
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl RemoteDesktop for NovitaDesktop {
    fn id(&self) -> &str {
        &self.sandbox_id
    }

    fn traffic_access_token(&self) -> Option<&str> {
        self.traffic_token.as_deref()
    }

    async fn set_timeout(&self, timeout_ms: u64) -> Result<(), SandboxError> {
        self.sdk.set_timeout(&self.sandbox_id, timeout_ms).await
    }

    fn host(&self, port: i64) -> String {
        format!("{port}-{}.{}", self.sandbox_id, self.domain)
    }

    async fn run(
        &self,
        command: &str,
        options: &RunOptions,
    ) -> Result<CommandResult, SandboxError> {
        self.run_command(command, options).await
    }

    async fn make_dir(&self, path: &str) -> Result<bool, SandboxError> {
        self.envd.make_dir(path).await
    }

    async fn list(
        &self,
        path: &str,
        signal: Option<&AbortSignal>,
    ) -> Result<Vec<RemoteEntry>, SandboxError> {
        check_aborted(signal)?;
        let entries = self.envd.list(path).await?;
        check_aborted(signal)?;
        Ok(entries)
    }

    async fn info(
        &self,
        path: &str,
        signal: Option<&AbortSignal>,
    ) -> Result<RemoteEntry, SandboxError> {
        check_aborted(signal)?;
        let entry = self.envd.info(path).await?;
        check_aborted(signal)?;
        Ok(entry)
    }

    async fn read(
        &self,
        path: &str,
        signal: Option<&AbortSignal>,
    ) -> Result<Vec<u8>, SandboxError> {
        check_aborted(signal)?;
        let bytes = self.envd.read(path).await?;
        check_aborted(signal)?;
        Ok(bytes)
    }

    async fn write(
        &self,
        files: Vec<(String, Vec<u8>)>,
        signal: Option<&AbortSignal>,
    ) -> Result<(), SandboxError> {
        check_aborted(signal)?;
        self.envd.write(&files).await?;
        check_aborted(signal)?;
        Ok(())
    }
}
