//! TS source: ~/projects/rakazo/apps/api/src/updater/updater-client.ts
//! (review M5 slice: `updater.status` / `updater.check` / `updater.apply`).
//!
//! Typed client for the Compose updater sidecar (bins/updater, i.e. the
//! Rust port of infra/updater). Deadlines and the 512 KiB response cap
//! mirror the TS constants exactly; error mapping is TS's: unconfigured
//! check/apply → 400 "Server updates are not enabled.", unreachable or
//! unreadable sidecar → 503, sidecar 4xx → 400 with its `error` detail,
//! sidecar 5xx → 503. `status` never errors: any failure or unsupported
//! capability set degrades to the unavailable status, as in TS.

use std::time::Duration;

use serde_json::{Value, json};

use crate::rpc::RpcError;

const STATUS_TIMEOUT_MS: u64 = 5_000;
const PLAN_TIMEOUT_MS: u64 = 30_000;
const APPLY_TIMEOUT_MS: u64 = 10_000;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const OFFICIAL_REPO_URL: &str = "https://github.com/elie222/rakazo";

/// Full official main request every UI-triggered check/apply posts.
fn official_main_request() -> Value {
    json!({ "repoUrl": OFFICIAL_REPO_URL, "branch": "main", "channel": "main" })
}

#[derive(Clone, Debug)]
pub struct UpdaterClient {
    base_url: Option<String>,
    token: Option<String>,
    revision: Option<String>,
}

impl Default for UpdaterClient {
    fn default() -> Self {
        Self::from_process_env()
    }
}

impl UpdaterClient {
    /// Environment-backed client (TS `updaterUrl` / `updaterToken` /
    /// `gitSha`): `RAKAZO_UPDATER_URL` must be an http(s) URL; anything
    /// else (including a malformed value) reads as unconfigured here
    /// rather than failing construction of the served router.
    pub fn from_process_env() -> Self {
        Self::from_getters(
            &|key| std::env::var(key).ok(),
            std::env::var("GIT_SHA")
                .ok()
                .filter(|v| !v.trim().is_empty()),
        )
    }

    pub fn from_getters(
        get: &dyn Fn(&str) -> Option<String>,
        revision: Option<String>,
    ) -> Self {
        let base_url = get("RAKAZO_UPDATER_URL")
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| {
                value.starts_with("http://") || value.starts_with("https://")
            })
            .filter(|value| !value.is_empty());
        let token = get("RAKAZO_UPDATER_TOKEN").filter(|value| !value.trim().is_empty());
        Self {
            base_url,
            token,
            revision,
        }
    }

    /// Test/explicit construction against a stub sidecar.
    pub fn with_endpoint(base_url: &str, token: &str, revision: Option<String>) -> Self {
        Self {
            base_url: Some(base_url.trim_end_matches('/').to_string()),
            token: Some(token.to_string()),
            revision,
        }
    }

    fn configured(&self) -> Option<(&str, &str)> {
        match (&self.base_url, &self.token) {
            (Some(base), Some(token)) => Some((base.as_str(), token.as_str())),
            _ => None,
        }
    }

    fn unavailable_status(&self) -> Value {
        json!({
            "available": false,
            "running": false,
            "currentTag": null,
            "previousTag": null,
            "revision": self.revision,
            "lastRun": null,
        })
    }

    /// One bounded sidecar request. Error mapping mirrors TS
    /// `requestJson` exactly (see module doc).
    async fn request_json(
        &self,
        path: &str,
        method: reqwest::Method,
        body: Option<&Value>,
        timeout_ms: u64,
    ) -> Result<Value, RpcError> {
        let Some((base_url, token)) = self.configured() else {
            return Err(RpcError::bad_request("Server updates are not enabled."));
        };
        let client = reqwest::Client::new();
        let mut request = client
            .request(method, format!("{base_url}{path}"))
            .bearer_auth(token)
            .timeout(Duration::from_millis(timeout_ms));
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|_| {
            RpcError {
                code: "SERVICE_UNAVAILABLE",
                message: "Could not reach the updater sidecar.".to_string(),
                status: 503,
            }
        })?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|_| {
            RpcError {
                code: "SERVICE_UNAVAILABLE",
                message: "The updater sidecar returned an unreadable response.".to_string(),
                status: 503,
            }
        })?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(RpcError {
                code: "SERVICE_UNAVAILABLE",
                message: "The updater sidecar returned an unreadable response.".to_string(),
                status: 503,
            });
        }
        if !status.is_success() {
            let detail = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|value| value.get("error").and_then(Value::as_str).map(str::trim).map(str::to_string))
                .filter(|text| !text.is_empty());
            let code = status.as_u16();
            if (400..500).contains(&code) {
                return Err(RpcError::bad_request(
                    detail.unwrap_or_else(|| "The updater refused the request.".to_string()),
                ));
            }
            return Err(RpcError {
                code: "SERVICE_UNAVAILABLE",
                message: detail
                    .unwrap_or_else(|| "The updater sidecar returned an error.".to_string()),
                status: 503,
            });
        }
        serde_json::from_slice::<Value>(&bytes).map_err(|_| RpcError {
            code: "SERVICE_UNAVAILABLE",
            message: "The updater sidecar returned an unreadable response.".to_string(),
            status: 503,
        })
    }

    fn supports_ui_updates(state: &Value) -> bool {
        state.get("capabilities").is_some_and(|caps| {
            caps.get("mainChannel").and_then(Value::as_bool) == Some(true)
                && caps.get("asyncApply").and_then(Value::as_bool) == Some(true)
        })
    }

    async fn ensure_supported(&self) -> Result<(), RpcError> {
        let state = self
            .request_json("/state", reqwest::Method::GET, None, STATUS_TIMEOUT_MS)
            .await?;
        if !Self::supports_ui_updates(&state) {
            return Err(RpcError::bad_request(
                "Update the updater sidecar before using UI-triggered updates.",
            ));
        }
        Ok(())
    }

    /// TS `status()`: best-effort state read; unconfigured, unreachable,
    /// or unsupported all degrade to the unavailable status.
    pub async fn status(&self) -> Value {
        if self.configured().is_none() {
            return self.unavailable_status();
        }
        let Ok(data) = self
            .request_json("/state", reqwest::Method::GET, None, STATUS_TIMEOUT_MS)
            .await
        else {
            return self.unavailable_status();
        };
        if !Self::supports_ui_updates(&data) {
            return self.unavailable_status();
        }
        let last_run = match data.get("lastRun") {
            Some(value @ Value::Object(_)) => value.clone(),
            _ => Value::Null,
        };
        json!({
            "available": true,
            "running": data.get("running").and_then(Value::as_bool).unwrap_or(false),
            "currentTag": data.get("currentTag").and_then(Value::as_str).map(Value::from).unwrap_or(Value::Null),
            "previousTag": data.get("previousTag").and_then(Value::as_str).map(Value::from).unwrap_or(Value::Null),
            "revision": self.revision,
            "lastRun": last_run,
        })
    }

    /// TS `check()`: admin-gated by the caller; verifies sidecar
    /// support, then plans the fixed official main request.
    pub async fn check(&self) -> Result<Value, RpcError> {
        self.ensure_supported().await?;
        let body = official_main_request();
        let data = self
            .request_json(
                "/plan",
                reqwest::Method::POST,
                Some(&body),
                PLAN_TIMEOUT_MS,
            )
            .await?;
        Ok(json!({
            "upToDate": data.get("upToDate").and_then(Value::as_bool).unwrap_or(false),
            "currentTag": data.get("currentTag").and_then(Value::as_str).map(Value::from).unwrap_or(Value::Null),
            "targetTag": data.get("targetTag").and_then(Value::as_str).map(Value::from).unwrap_or(Value::Null),
            "targetCommit": data.get("targetCommit").and_then(Value::as_str).map(Value::from).unwrap_or(Value::Null),
            "reason": data.get("reason").and_then(Value::as_str).unwrap_or(""),
        }))
    }

    /// TS `apply()`: one async apply post; never retried here — the
    /// caller observes completion through `status`. Exactly one sidecar
    /// action per call.
    pub async fn apply(&self) -> Result<Value, RpcError> {
        self.ensure_supported().await?;
        let body = official_main_request();
        self.request_json(
            "/apply?async=1",
            reqwest::Method::POST,
            Some(&body),
            APPLY_TIMEOUT_MS,
        )
        .await?;
        Ok(json!({ "started": true }))
    }
}
