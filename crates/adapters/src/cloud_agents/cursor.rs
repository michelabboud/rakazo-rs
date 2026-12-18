//! The Cursor v1 cloud-agent provider (TOOL-24
//! T24-30): wire formats and credential handling
//! stay inside this adapter. No redirects, a 30 s
//! bound per request, and answers read only to
//! 1,000,000 bytes. TS source:
//! `providers/cloud-agent/cursor/cursor-cloud-agent.ts`.
//!
//! The base address defaults to Cursor's; naming
//! another one is how tests run the provider
//! against a loopback server (TS injects `fetch`).

use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    CloudAgentCapabilities, CloudAgentError, CloudAgentImage, CloudAgentInfo, CloudAgentStatus,
    CloudCallContext, CloudAgentProvider, LaunchRequest, RejectReason, ReplyRequest,
    RetryReason, Snapshot,
};

const DEFAULT_BASE: &str = "https://api.cursor.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY_BYTES: usize = 1_000_000;

#[derive(Deserialize)]
struct WireAgent {
    id: String,
    #[serde(default)]
    name: Option<String>,
    status: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    latest_run_id: Option<String>,
}

#[derive(Deserialize)]
struct WireRun {
    id: String,
    status: String,
    #[serde(default)]
    git: Option<WireGit>,
}

#[derive(Deserialize)]
struct WireGit {
    branches: Vec<WireBranch>,
}

#[derive(Deserialize)]
struct WireBranch {
    #[serde(default)]
    branch: Option<String>,
    #[serde(default, rename = "prUrl")]
    pr_url: Option<String>,
}

/// The remote id Cursor mints from an idempotency
/// key: SHA-256 with the version and variant bits
/// set, shaped as a `bc-` uuid.
pub fn cursor_agent_id(key: &str) -> String {
    let mut bytes = Sha256::digest(key.as_bytes()).to_vec();
    bytes[6] = (bytes[6] & 15) | 64;
    bytes[8] = (bytes[8] & 63) | 128;
    let hex: String = bytes[..16].iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "bc-{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Percent-encode one path segment the way
/// `encodeURIComponent` does.
pub fn encode_segment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*'
            | b'\'' | b'(' | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The wire facts one snapshot mapping reads.
pub struct SnapshotInput<'a> {
    pub agent_id: &'a str,
    pub agent_name: Option<&'a str>,
    pub agent_url: Option<&'a str>,
    pub agent_archived: bool,
    pub run_status: &'a str,
    pub run_id: &'a str,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
}

/// Map one wire agent and run to a snapshot (the
/// status mapping both Cursor shapes share).
pub fn handle_snapshot(input: SnapshotInput<'_>) -> Snapshot {
    let SnapshotInput {
        agent_id,
        agent_name,
        agent_url,
        agent_archived,
        run_status,
        run_id,
        branch,
        pr_url,
    } = input;
    let status = match run_status {
        "FINISHED" => CloudAgentStatus::Finished,
        "CANCELLED" => CloudAgentStatus::Cancelled,
        "ERROR" => CloudAgentStatus::Failed,
        "EXPIRED" => CloudAgentStatus::Expired,
        _ if agent_archived => CloudAgentStatus::Expired,
        _ => CloudAgentStatus::Running,
    };
    let url = match agent_url {
        Some(url) if !url.is_empty() => url.to_owned(),
        _ => format!("https://cursor.com/agents/{}", encode_segment(agent_id)),
    };
    Snapshot {
        id: agent_id.to_owned(),
        title: match agent_name {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => "Cloud agent".to_owned(),
        },
        status,
        url,
        branch: branch.filter(|value| !value.is_empty()),
        pr_url: pr_url.filter(|value| !value.is_empty()),
        latest_run_id: Some(run_id.to_owned()),
    }
}

/// The real Cursor adapter.
pub struct CursorCloudAgentProvider {
    api_key: String,
    base_url: String,
    client: reqwest::Client,
}

impl CursorCloudAgentProvider {
    pub fn new(api_key: &str) -> Result<Self, String> {
        Self::with_base(api_key, None)
    }

    pub fn with_base(api_key: &str, base_url: Option<&str>) -> Result<Self, String> {
        Self::with_options(api_key, base_url, REQUEST_TIMEOUT)
    }

    /// `timeout_ms` bounds each request (TS
    /// `timeoutMs`); production uses the 30 s default.
    pub fn with_options(
        api_key: &str,
        base_url: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let api_key = api_key.trim();
        if api_key.is_empty() {
            return Err("CURSOR_API_KEY is required".to_owned());
        }
        let base_url = base_url
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_BASE)
            .trim_end_matches('/')
            .to_owned();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            api_key: api_key.to_owned(),
            base_url,
            client,
        })
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        cx: &CloudCallContext,
        allow_conflict: bool,
    ) -> Result<Option<Value>, CloudAgentError> {
        if cx.signal.is_aborted() {
            return Err(CloudAgentError::Unclear);
        }
        let url = format!("{}{path}", self.base_url);
        let mut builder = self
            .client
            .request(method, &url)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Accept", "application/json");
        if let Some(body) = &body {
            builder = builder.header("Content-Type", "application/json").json(body);
        }
        let response = builder.send().await.map_err(|_| CloudAgentError::Unclear)?;
        let status = response.status();
        if !status.is_success() {
            if allow_conflict && status.as_u16() == 409 {
                return Ok(None);
            }
            return Err(classify_status(status.as_u16(), response.headers()));
        }
        if status.as_u16() == 204 {
            return Ok(Some(json!({})));
        }
        let mut bytes: Vec<u8> = Vec::new();
        let mut stream = response;
        while let Some(chunk) = stream.chunk().await.map_err(|_| CloudAgentError::Unclear)? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX_BODY_BYTES {
                return Err(CloudAgentError::Unclear);
            }
        }
        serde_json::from_slice::<Value>(&bytes)
            .map(Some)
            .map_err(|_| CloudAgentError::Unclear)
    }

    async fn agent(
        &self,
        id: &str,
        cx: &CloudCallContext,
    ) -> Result<WireAgent, CloudAgentError> {
        let value = self
            .request(
                reqwest::Method::GET,
                &format!("/v1/agents/{}", encode_segment(id)),
                None,
                cx,
                false,
            )
            .await?
            .unwrap_or(Value::Null);
        let agent: WireAgent =
            serde_json::from_value(value).map_err(|_| CloudAgentError::Unclear)?;
        if agent.id.is_empty() || agent.id != id {
            return Err(CloudAgentError::Unclear);
        }
        Ok(agent)
    }

    fn handle(&self, agent: &WireAgent, run: &WireRun) -> Snapshot {
        let first = run.git.as_ref().and_then(|git| git.branches.first());
        handle_snapshot(SnapshotInput {
            agent_id: &agent.id,
            agent_name: agent.name.as_deref(),
            agent_url: agent.url.as_deref(),
            agent_archived: agent.status == "ARCHIVED",
            run_status: &run.status,
            run_id: &run.id,
            branch: first.and_then(|branch| branch.branch.clone()),
            pr_url: first.and_then(|branch| branch.pr_url.clone()),
        })
    }
}

fn classify_status(
    status: u16,
    headers: &reqwest::header::HeaderMap,
) -> CloudAgentError {
    match status {
        404 => CloudAgentError::rejected(RejectReason::NotFound),
        400 | 409 | 422 => CloudAgentError::rejected(RejectReason::Invalid),
        401 | 403 => CloudAgentError::retry_later(RetryReason::Credential, None),
        429 => CloudAgentError::retry_later(
            RetryReason::RateLimited,
            retry_after_ms(headers),
        ),
        _ => CloudAgentError::Unclear,
    }
}

/// Retry-After as delta-seconds or an HTTP date.
fn retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        let seconds: u64 = value.parse().ok()?;
        return Some(Duration::from_millis(seconds.saturating_mul(1_000)));
    }
    let when = parse_http_date(value)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    let delta = when - now;
    Some(Duration::from_secs_f64(if delta > 0.0 { delta } else { 0.0 }))
}

/// Parse an IMF-fixdate (`Wed, 21 Oct 2015 07:28:00 GMT`)
/// to seconds since the epoch.
fn parse_http_date(text: &str) -> Option<f64> {
    let rest = text.split(", ").nth(1).unwrap_or(text);
    let mut parts = rest.split_whitespace();
    let day: i64 = parts.next()?.parse().ok()?;
    let month_name = parts.next()?;
    let month = match month_name {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    let mut clock = time.split(':');
    let hour: i64 = clock.next()?.parse().ok()?;
    let minute: i64 = clock.next()?.parse().ok()?;
    let second: i64 = clock.next()?.parse().ok()?;
    if parts.next() != Some("GMT") {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3_600 + minute * 60 + second) as f64)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[async_trait]
impl CloudAgentProvider for CursorCloudAgentProvider {
    fn describe(&self) -> CloudAgentInfo {
        CloudAgentInfo {
            id: "cursor".to_owned(),
            contract_version: "1",
            adapter_version: "0.1.0",
            capabilities: CloudAgentCapabilities {
                launch: true,
                reply: true,
                cancel: true,
                offline: false,
            },
        }
    }

    async fn launch(
        &self,
        request: &LaunchRequest,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        // Cursor's client-supplied id makes create
        // replay safe after a lost response.
        let id = cursor_agent_id(&request.idempotency_key);
        let mut prompt = json!({ "text": request.prompt });
        if !request.images.is_empty() {
            prompt["images"] =
                Value::Array(request.images.iter().map(CloudAgentImage::to_json).collect());
        }
        let mut body = json!({ "agentId": id, "prompt": prompt });
        if let Some(repository) = &request.repository {
            body["repos"] = json!([{ "url": repository }]);
        }
        if let Some(open_pr) = request.open_pr {
            body["autoCreatePR"] = json!(open_pr);
        }
        let response = self
            .request(reqwest::Method::POST, "/v1/agents", Some(body), cx, true)
            .await?;
        if response.is_none() {
            // A duplicate create may precede read
            // visibility. Failure to observe it is
            // still ambiguous and must not terminate
            // recovery of accepted work.
            return self
                .get(&id, None, cx)
                .await
                .map_err(|_| CloudAgentError::Unclear);
        }
        let value = response.unwrap_or(Value::Null);
        let parsed: Value = value;
        let agent_value = parsed.get("agent").cloned().unwrap_or(Value::Null);
        let run_value = parsed.get("run").cloned().unwrap_or(Value::Null);
        let agent: WireAgent =
            serde_json::from_value(agent_value).map_err(|_| CloudAgentError::Unclear)?;
        let run: WireRun =
            serde_json::from_value(run_value).map_err(|_| CloudAgentError::Unclear)?;
        if agent.id.is_empty() || agent.id != id {
            return Err(CloudAgentError::Unclear);
        }
        Ok(self.handle(&agent, &run))
    }

    async fn get(
        &self,
        id: &str,
        run: Option<&str>,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        let agent = self.agent(id, cx).await?;
        let path = format!("/v1/agents/{}/runs", encode_segment(id));
        match run {
            None => {
                // The newest-first run list, not agent
                // metadata, says whether a follow-up
                // was accepted.
                let value = self
                    .request(
                        reqwest::Method::GET,
                        &format!("{path}?limit=1"),
                        None,
                        cx,
                        false,
                    )
                    .await?
                    .unwrap_or(Value::Null);
                let items = value
                    .get("items")
                    .and_then(Value::as_array)
                    .ok_or(CloudAgentError::Unclear)?;
                let first = items.first().ok_or(CloudAgentError::Unclear)?;
                let run: WireRun =
                    serde_json::from_value(first.clone()).map_err(|_| CloudAgentError::Unclear)?;
                if run.id.is_empty() {
                    return Err(CloudAgentError::Unclear);
                }
                Ok(self.handle(&agent, &run))
            }
            Some(run_id) => {
                let value = self
                    .request(
                        reqwest::Method::GET,
                        &format!("{path}/{}", encode_segment(run_id)),
                        None,
                        cx,
                        false,
                    )
                    .await?
                    .unwrap_or(Value::Null);
                let run: WireRun =
                    serde_json::from_value(value).map_err(|_| CloudAgentError::Unclear)?;
                if run.id.is_empty() || run.id != run_id {
                    return Err(CloudAgentError::Unclear);
                }
                Ok(self.handle(&agent, &run))
            }
        }
    }

    async fn reply(
        &self,
        id: &str,
        request: &ReplyRequest,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        // Read metadata first: no fallible GET after
        // a successful mutating POST. A failed read
        // means nothing was sent, so the caller can
        // safely resend.
        let agent = self.agent(id, cx).await.map_err(|error| match error {
            CloudAgentError::Rejected(_) | CloudAgentError::RetryLater { .. } => error,
            CloudAgentError::Unclear => {
                CloudAgentError::retry_later(RetryReason::Unavailable, None)
            }
        })?;
        if agent.status == "ARCHIVED" {
            return Err(CloudAgentError::rejected(RejectReason::Expired));
        }
        let mut prompt = json!({ "text": request.prompt });
        if !request.images.is_empty() {
            prompt["images"] =
                Value::Array(request.images.iter().map(CloudAgentImage::to_json).collect());
        }
        // Follow-ups have no idempotency key. A busy
        // agent may already be running an earlier
        // attempt of this one, so the caller must
        // observe the run list, not resend.
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/v1/agents/{}/runs", encode_segment(id)),
                Some(json!({ "prompt": prompt })),
                cx,
                true,
            )
            .await?;
        let Some(value) = response else {
            return Err(CloudAgentError::Unclear);
        };
        let run_value = value.get("run").cloned().unwrap_or(Value::Null);
        let run: WireRun =
            serde_json::from_value(run_value).map_err(|_| CloudAgentError::Unclear)?;
        if run.id.is_empty() {
            return Err(CloudAgentError::Unclear);
        }
        Ok(self.handle(&agent, &run))
    }

    async fn cancel(
        &self,
        id: &str,
        run: Option<&str>,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        let snapshot = self.get(id, run, cx).await?;
        if snapshot.status != super::CloudAgentStatus::Running {
            return Ok(snapshot);
        }
        let latest = snapshot.latest_run_id.clone().unwrap_or_default();
        // 409 means the run already ended; the read
        // below observes how.
        let _ = self
            .request(
                reqwest::Method::POST,
                &format!(
                    "/v1/agents/{}/runs/{}/cancel",
                    encode_segment(id),
                    encode_segment(&latest)
                ),
                Some(json!({})),
                cx,
                true,
            )
            .await?;
        // Cancellation may still be in progress.
        // Never report success before observing it.
        self.get(id, Some(&latest), cx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_ids_are_version_shaped() {
        let id = cursor_agent_id("agent-1");
        assert!(id.starts_with("bc-"), "{id}");
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(parts.len(), 6);
        assert_eq!(parts[3].len(), 4);
        assert!(parts[3].starts_with('4'), "{id}");
        assert!(parts[4].starts_with(|c: char| ('8'..='b').contains(&c)), "{id}");
        assert_eq!(cursor_agent_id("agent-1"), id);
        assert_ne!(cursor_agent_id("agent-2"), id);
    }

    #[test]
    fn http_dates_parse() {
        // Wed, 21 Oct 2015 07:28:00 GMT = 1445412480.
        assert_eq!(parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT"), Some(1_445_412_480.0));
        assert_eq!(parse_http_date("21 Oct 2015 07:28:00 GMT"), Some(1_445_412_480.0));
        assert_eq!(parse_http_date("nonsense"), None);
    }

    #[test]
    fn status_mapping_follows_ts() {
        let snap = |run: &str, archived: bool| {
            handle_snapshot(SnapshotInput {
                agent_id: "a",
                agent_name: None,
                agent_url: None,
                agent_archived: archived,
                run_status: run,
                run_id: "r1",
                branch: None,
                pr_url: None,
            })
        };
        assert_eq!(snap("FINISHED", false).status, CloudAgentStatus::Finished);
        assert_eq!(snap("CANCELLED", false).status, CloudAgentStatus::Cancelled);
        assert_eq!(snap("ERROR", false).status, CloudAgentStatus::Failed);
        assert_eq!(snap("EXPIRED", false).status, CloudAgentStatus::Expired);
        assert_eq!(snap("RUNNING", true).status, CloudAgentStatus::Expired);
        assert_eq!(snap("SOMETHING_NEW", false).status, CloudAgentStatus::Running);
        assert_eq!(snap("CREATING", false).title, "Cloud agent");
        assert_eq!(snap("CREATING", false).url, "https://cursor.com/agents/a");
    }
}
