//! The E2B client (TOOL-50; TS `e2b-sandbox.ts` over the
//! `@e2b/desktop` 2.5.0 / `e2b` 2.56.0 SDKs): control calls
//! against `https://api.e2b.app` (create, connect, pause, kill,
//! timeout, state) and the desktop a created computer starts
//! (Xvfb and the session, as the desktop SDK's create does).
//! Commands and files run over the [envd](super::envd) client.
//! No call is retried here (T50-1): the lifecycle and job runner
//! own retries, and a resent create could start a second machine.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::computers::{ComputerSize, SandboxError};
use crate::types::AbortSignal;

use super::envd::{self, EnvdClient, EnvdConfig};
use super::remote_desktop::{
    CommandResult, CreateOptions, RemoteDesktop, RemoteDesktopSdk, RemoteEntry, RunOptions,
};

/// The rakazo-sized template (TS `E2B_COMPUTER_TEMPLATE`).
pub const E2B_COMPUTER_TEMPLATE: &str = "rakazo-computer";
/// E2B's stock desktop image (TS `E2B_DESKTOP_TEMPLATE`).
pub const E2B_DESKTOP_TEMPLATE: &str = "desktop";

const ENVD_PORT: i64 = 49983;
const REQUEST_TIMEOUT_MS: u64 = 60_000;

/// Milliseconds to the API's whole seconds (`timeoutToSeconds`).
fn timeout_to_seconds(timeout_ms: u64) -> u64 {
    timeout_ms.div_ceil(1000)
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_millis(REQUEST_TIMEOUT_MS))
        .build()
        .unwrap_or_default()
}

/// The E2B control client plus desktop factory (TS `e2bSdk`
/// wrapped by `withRateLimitErrors`).
pub struct E2bSdk {
    http: reqwest::Client,
    api_url: String,
    api_key: String,
    domain: String,
    envd_base: Option<String>,
}

impl E2bSdk {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_domain(api_key, "e2b.app")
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
            domain: "e2b.app".to_owned(),
            envd_base: Some(envd_base.into().trim_end_matches('/').to_owned()),
        }
    }

    fn envd_url(&self, domain: &str) -> String {
        if let Some(base) = &self.envd_base {
            return base.clone();
        }
        format!("https://sandbox.{domain}")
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

    fn desktop(&self, info: &CreateInfo) -> E2bDesktop {
        E2bDesktop {
            sdk: self.clone_handle(),
            envd: EnvdClient::new(
                self.http.clone(),
                EnvdConfig {
                    base_url: self.envd_url(&info.domain),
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

    fn clone_handle(&self) -> E2bSdk {
        E2bSdk {
            http: self.http.clone(),
            api_url: self.api_url.clone(),
            api_key: self.api_key.clone(),
            domain: self.domain.clone(),
            envd_base: self.envd_base.clone(),
        }
    }

    async fn kill_inner(&self, id: &str) -> Result<bool, SandboxError> {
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
}

struct CreateInfo {
    sandbox_id: String,
    domain: String,
    envd_version: String,
    envd_access_token: Option<String>,
    traffic_access_token: Option<String>,
}

fn parse_create_info(value: &Value, fallback_domain: &str) -> CreateInfo {
    CreateInfo {
        sandbox_id: value
            .get("sandboxID")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        domain: value
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or(fallback_domain)
            .to_owned(),
        envd_version: value
            .get("envdVersion")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        envd_access_token: value
            .get("envdAccessToken")
            .and_then(Value::as_str)
            .map(str::to_owned),
        traffic_access_token: value
            .get("trafficAccessToken")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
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

#[async_trait::async_trait]
impl RemoteDesktopSdk for E2bSdk {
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
            "envVars": { "DISPLAY": ":0" },
        });
        if options.on_timeout_pause {
            body["autoPause"] = json!(true);
            body["autoResume"] = json!({ "enabled": options.auto_resume });
        }
        let (status, value) = self
            .control(reqwest::Method::POST, "/v2/sandboxes", Some(body))
            .await?;
        if status != 200 {
            return Err(envd::response_error(status, &value, ""));
        }
        let info = parse_create_info(&value, &self.domain);
        if version_lt(&info.envd_version, "0.1.0") {
            let _ = self.kill_inner(&info.sandbox_id).await;
            return Err(SandboxError::Other(
                "You need to update the template to use the new SDK.".to_owned(),
            ));
        }
        let desktop = self.desktop(&info);
        // The desktop SDK starts the display session as part of
        // create, and kills the sandbox when that fails.
        if let Err(error) = start_desktop(&desktop.envd, options.resolution).await {
            let _ = self.kill_inner(&info.sandbox_id).await;
            return Err(error);
        }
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
                &format!("/v2/sandboxes/{id}/connect"),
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
        let info = parse_create_info(&value, &self.domain);
        Ok(Arc::new(self.desktop(&info)))
    }

    async fn is_running(
        &self,
        id: &str,
        _signal: &AbortSignal,
    ) -> Option<Result<bool, SandboxError>> {
        Some(self.is_running_inner(id).await)
    }

    async fn pause(&self, id: &str) -> Result<(), SandboxError> {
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

    async fn kill(&self, id: &str) -> Result<bool, SandboxError> {
        self.kill_inner(id).await
    }
}

impl E2bSdk {
    async fn is_running_inner(&self, id: &str) -> Result<bool, SandboxError> {
        let (status, value) = self
            .control(reqwest::Method::GET, &format!("/sandboxes/{id}"), None)
            .await?;
        if status == 404 {
            return Err(envd::sandbox_not_found(&format!("Sandbox {id} not found")));
        }
        if status != 200 {
            return Err(envd::response_error(status, &value, ""));
        }
        Ok(value.get("state").and_then(Value::as_str) == Some("running"))
    }

    async fn set_timeout_inner(&self, id: &str, timeout_ms: u64) -> Result<(), SandboxError> {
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
}

/// One E2B computer (TS the desktop `Sandbox` handle).
pub struct E2bDesktop {
    sdk: E2bSdk,
    envd: EnvdClient,
    sandbox_id: String,
    domain: String,
    traffic_token: Option<String>,
}

#[async_trait::async_trait]
impl RemoteDesktop for E2bDesktop {
    fn id(&self) -> &str {
        &self.sandbox_id
    }

    fn traffic_access_token(&self) -> Option<&str> {
        self.traffic_token.as_deref()
    }

    async fn set_timeout(&self, timeout_ms: u64) -> Result<(), SandboxError> {
        self.sdk
            .set_timeout_inner(&self.sandbox_id, timeout_ms)
            .await
    }

    fn host(&self, port: i64) -> String {
        format!("{port}-{}.{}", self.sandbox_id, self.domain)
    }

    async fn run(
        &self,
        command: &str,
        options: &RunOptions,
    ) -> Result<CommandResult, SandboxError> {
        self.envd.run(command, options).await
    }

    async fn make_dir(&self, path: &str) -> Result<bool, SandboxError> {
        self.envd.make_dir(path).await
    }

    async fn list(
        &self,
        path: &str,
        _signal: Option<&AbortSignal>,
    ) -> Result<Vec<RemoteEntry>, SandboxError> {
        self.envd.list(path).await
    }

    async fn info(
        &self,
        path: &str,
        _signal: Option<&AbortSignal>,
    ) -> Result<RemoteEntry, SandboxError> {
        self.envd.info(path).await
    }

    async fn read(
        &self,
        path: &str,
        _signal: Option<&AbortSignal>,
    ) -> Result<Vec<u8>, SandboxError> {
        self.envd.read(path).await
    }

    async fn write(
        &self,
        files: Vec<(String, Vec<u8>)>,
        _signal: Option<&AbortSignal>,
    ) -> Result<(), SandboxError> {
        self.envd.write(&files).await
    }
}

/// The desktop start inside create (TS `@e2b/desktop` `_start`):
/// Xvfb in the background, wait for the display, then the session
/// manager, waited on likewise.
pub(crate) async fn start_desktop(
    envd: &EnvdClient,
    resolution: (u32, u32),
) -> Result<(), SandboxError> {
    let (width, height) = resolution;
    let background = RunOptions {
        timeout_ms: Some(0),
        ..Default::default()
    };
    let xvfb = envd
        .start_process(
            &format!(
                "Xvfb :0 -ac -screen 0 {width}x{height}x24 -retro -dpi 96 -nolisten tcp -nolisten unix"
            ),
            &background,
        )
        .await?;
    drop(xvfb);
    if !wait_and_verify(envd, "xdpyinfo -display :0", 10).await? {
        return Err(SandboxError::Other(
            "TimeoutError: Could not start Xvfb".to_owned(),
        ));
    }
    let session = envd.start_process("startxfce4", &background).await?;
    drop(session);
    if !wait_and_verify(
        envd,
        "pgrep -x xfce4-session >/dev/null && pgrep -x xfwm4 >/dev/null && pgrep -x xfdesktop >/dev/null",
        60,
    )
    .await?
    {
        return Err(SandboxError::Other(
            "TimeoutError: Could not start XFCE".to_owned(),
        ));
    }
    Ok(())
}

async fn wait_and_verify(
    envd: &EnvdClient,
    command: &str,
    timeout_secs: u64,
) -> Result<bool, SandboxError> {
    let mut elapsed_ms = 0u64;
    loop {
        let result = envd.run(command, &RunOptions::default()).await?;
        if result.exit_code == 0 {
            return Ok(true);
        }
        if elapsed_ms >= timeout_secs * 1000 {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        elapsed_ms += 500;
    }
}
