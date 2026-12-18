//! The T3 Code provider (TOOL-26): T3 Code threads
//! over its orchestrator MCP tools, with the wire
//! formats, failure codes, and hold detection
//! inside this adapter. TS source:
//! `providers/cloud-agent/t3code/t3code-cloud-agent.ts`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::mcp_transport::{McpCallError, McpTransport};
use super::{
    CloudAgentCapabilities, CloudAgentError, CloudAgentInfo, CloudAgentProvider,
    CloudAgentStatus, CloudCallContext, LaunchRequest, RejectReason, ReplyRequest, RetryReason,
    Snapshot,
};

const HOLD_MS: f64 = 60_000.0;
const RUN_LIMIT: u64 = 50;
const OPEN_PR_NOTE: &str = "When you finish, open a pull request with your changes.";
const INVALID_CODES: [&str; 5] = [
    "invalid_request",
    "capability_denied",
    "thread_not_sendable",
    "runtime_mode_escalation_denied",
    "interaction_mode_escalation_denied",
];
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// What the provider needs to reach one T3 Code
/// environment and renew its token (TS
/// `T3CodeCloudAgentOptions.onTokenRejected`).
pub type TokenRejectedHook =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), ()>> + Send>> + Send + Sync>;

/// The token source seam the worker fills
/// (stored OAuth grant read/refresh/replace).
#[async_trait]
pub trait McpTokenSource: Send + Sync {
    /// A token that may be used now, renewing an
    /// expired grant where the broker can.
    async fn tokens(&self) -> Option<TokenGrant>;
    /// The held token was refused: renew it, or
    /// drop it so the connection needs a reconnect.
    /// `Ok` only when a replacement replaced it.
    async fn replace_rejected_token(&self) -> Result<(), ()>;
    fn discovery_state(&self) -> Option<Value>;
    fn access_token_expires_at(&self) -> Option<i64>;
}

/// One grant's usable facts.
#[derive(Clone, Debug)]
pub struct TokenGrant {
    pub access_token: String,
    pub scope: Option<String>,
}

/// The T3 Code adapter.
pub struct T3CodeCloudAgentProvider {
    endpoint: String,
    token: Option<String>,
    token_source: Option<Arc<dyn McpTokenSource>>,
    transport: Arc<dyn McpTransport>,
    on_token_rejected: Option<TokenRejectedHook>,
}

impl T3CodeCloudAgentProvider {
    pub fn new(
        endpoint: impl Into<String>,
        token: Option<String>,
        transport: Arc<dyn McpTransport>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            token: token.map(|text| text.trim().to_owned()).filter(|text| !text.is_empty()),
            token_source: None,
            transport,
            on_token_rejected: None,
        }
    }

    pub fn with_token_rejected_hook(mut self, hook: TokenRejectedHook) -> Self {
        self.on_token_rejected = Some(hook);
        self
    }

    /// Read the token from the grant source per
    /// call, so a renewal takes effect at once
    /// (TS reads `oauth.tokens()` inside `call`).
    pub fn with_token_source(mut self, source: Arc<dyn McpTokenSource>) -> Self {
        self.token_source = Some(source);
        self
    }

    async fn current_token(&self) -> Result<String, CloudAgentError> {
        if let Some(source) = &self.token_source {
            return source
                .tokens()
                .await
                .map(|grant| grant.access_token)
                .filter(|text| !text.trim().is_empty())
                .ok_or(CloudAgentError::rejected(RejectReason::Expired));
        }
        self.token
            .clone()
            .ok_or(CloudAgentError::rejected(RejectReason::Expired))
    }

    /// One tool call. `Ok(None)` is a declared
    /// failure the caller named as expected.
    async fn call(
        &self,
        tool: &str,
        args: Value,
        cx: &CloudCallContext,
        expected: Option<fn(&Failure) -> bool>,
    ) -> Result<Option<Value>, CloudAgentError> {
        let token = self.current_token().await?;
        if cx.signal.is_aborted() {
            return Err(CloudAgentError::Unclear);
        }
        let envelope = match self
            .transport
            .call_tool(&self.endpoint, Some(&token), tool, &args, CALL_TIMEOUT, &cx.signal)
            .await
        {
            Ok(envelope) => envelope,
            Err(error) => return Err(self.map_call_error(error).await),
        };
        let Some(is_error) = envelope.get("isError").and_then(Value::as_bool) else {
            return Err(CloudAgentError::Unclear);
        };
        if !is_error {
            return Ok(Some(
                envelope.get("structuredContent").cloned().unwrap_or(Value::Null),
            ));
        }
        let failure = failure_of(envelope.get("content"));
        if let (Some(failure), Some(expected)) = (&failure, expected)
            && expected(failure)
        {
            return Ok(None);
        }
        let code = failure.as_ref().map(|failure| failure.code.as_str());
        match code {
            Some("thread_not_found" | "run_not_found") => {
                Err(CloudAgentError::rejected(RejectReason::NotFound))
            }
            Some(code) if INVALID_CODES.contains(&code) => {
                Err(CloudAgentError::rejected(RejectReason::Invalid))
            }
            _ => Err(CloudAgentError::Unclear),
        }
    }

    async fn map_call_error(&self, error: McpCallError) -> CloudAgentError {
        match error {
            McpCallError::Http { code: 401, .. } => {
                // Expired or revoked token: renew
                // once; a replacement retries later.
                let replaced = match &self.on_token_rejected {
                    Some(hook) => hook().await.is_ok(),
                    None => false,
                };
                if replaced {
                    CloudAgentError::retry_later(RetryReason::Credential, None)
                } else {
                    CloudAgentError::rejected(RejectReason::Expired)
                }
            }
            McpCallError::Http { code: 403, .. } => {
                CloudAgentError::retry_later(RetryReason::Credential, None)
            }
            McpCallError::Http { code: 429, retry_after } => {
                CloudAgentError::retry_later(RetryReason::RateLimited, retry_after)
            }
            other if other.invalid_params() => {
                CloudAgentError::rejected(RejectReason::Invalid)
            }
            _ => CloudAgentError::Unclear,
        }
    }

    async fn call_required(
        &self,
        tool: &str,
        args: Value,
        cx: &CloudCallContext,
    ) -> Result<Value, CloudAgentError> {
        match self.call(tool, args, cx, None).await {
            Ok(Some(value)) => Ok(value),
            Ok(None) => Err(CloudAgentError::Unclear),
            Err(error) => Err(error),
        }
    }

    async fn project_for(
        &self,
        repository: &str,
        cx: &CloudCallContext,
    ) -> Result<String, CloudAgentError> {
        let wanted = repository_key(repository);
        let mut cursor: Option<u64> = Some(0);
        while let Some(cursor_value) = cursor {
            let parsed = self
                .call_required(
                    "t3_project_list",
                    json!({ "cursor": cursor_value, "limit": 100 }),
                    cx,
                )
                .await?;
            let Some(projects) = parsed.get("projects").and_then(Value::as_array) else {
                return Err(CloudAgentError::Unclear);
            };
            let next = parsed.get("nextCursor").cloned().unwrap_or(Value::Null);
            let next_cursor = match &next {
                Value::Null => None,
                Value::Number(number) => match number.as_u64() {
                    Some(value) if value > cursor_value => Some(value),
                    _ => return Err(CloudAgentError::Unclear),
                },
                _ => return Err(CloudAgentError::Unclear),
            };
            for project in projects {
                let archived = project
                    .get("archivedAt")
                    .is_some_and(|value| !value.is_null());
                if archived {
                    continue;
                }
                let identity = project.get("repositoryIdentity");
                let keys = [
                    identity
                        .and_then(|value| value.get("canonicalKey"))
                        .and_then(Value::as_str),
                    identity.and_then(|value| value.get("webUrl")).and_then(Value::as_str),
                    identity
                        .and_then(|value| value.get("origin"))
                        .and_then(|value| value.get("canonicalKey"))
                        .and_then(Value::as_str),
                ];
                if keys
                    .iter()
                    .any(|key| key.is_some_and(|key| repository_key(key) == wanted))
                {
                    let id = project
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .ok_or(CloudAgentError::Unclear)?;
                    return Ok(id.to_owned());
                }
            }
            cursor = next_cursor;
        }
        // T3 Code runs only projects already on its
        // machine, and none has this repository.
        Err(CloudAgentError::rejected(RejectReason::Invalid))
    }

    async fn first_model(&self, cx: &CloudCallContext) -> Result<Value, CloudAgentError> {
        let parsed = self
            .call_required("orchestrator_capabilities", json!({}), cx)
            .await?;
        let Some(providers) = parsed.get("providers").and_then(Value::as_array) else {
            return Err(CloudAgentError::Unclear);
        };
        for provider in providers {
            let instance = provider
                .get("providerInstanceId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let models = provider
                .get("models")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let constraints = provider
                .get("constraints")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if let Some(first) = models.first()
                && constraints.is_empty()
            {
                let model = first
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or(CloudAgentError::Unclear)?;
                return Ok(json!({ "instanceId": instance, "model": model }));
            }
        }
        Err(CloudAgentError::rejected(RejectReason::Invalid))
    }

}

struct Inspected {
    snapshot: Snapshot,
    queued: bool,
    held: bool,
}

struct Failure {
    code: String,
    message: String,
}

fn failure_of(content: Option<&Value>) -> Option<Failure> {
    let blocks = content?.as_array()?;
    let first = blocks.first()?;
    if first.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    let text = first.get("text").and_then(Value::as_str)?;
    let parsed: Value = serde_json::from_str(text).ok()?;
    if parsed.get("_tag").and_then(Value::as_str) != Some("OrchestratorMcpFailure") {
        return None;
    }
    let code = parsed.get("code").and_then(Value::as_str)?.to_owned();
    let message = parsed
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Some(Failure { code, message })
}

fn needs_model(failure: &Failure) -> bool {
    failure.code == "invalid_request" && failure.message.contains("modelSelection")
}

fn not_queued(failure: &Failure) -> bool {
    failure.code == "orchestration_error"
}

fn status_of(status: &str) -> CloudAgentStatus {
    match status {
        "completed" | "idle" => CloudAgentStatus::Finished,
        "failed" => CloudAgentStatus::Failed,
        "cancelled" | "interrupted" | "rolled_back" => CloudAgentStatus::Cancelled,
        _ => CloudAgentStatus::Running,
    }
}

/// `host/path` without scheme, `.git`, or trailing
/// slash: T3 Code's canonical repository key.
fn repository_key(value: &str) -> String {
    let trimmed = value.trim().to_ascii_lowercase();
    let without_scheme = match trimmed.find("://") {
        Some(at) if trimmed[..at]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase())
            && trimmed[..at]
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || "+-.".contains(ch)) =>
        {
            &trimmed[at + 3..]
        }
        _ => &trimmed,
    };
    let without_slashes = without_scheme.trim_end_matches('/');
    without_slashes.strip_suffix(".git").unwrap_or(without_slashes).to_owned()
}

fn parse_time_ms(value: Option<&Value>) -> f64 {
    let text = value.and_then(Value::as_str).unwrap_or_default();
    match chrono::DateTime::parse_from_rfc3339(text) {
        Ok(parsed) => parsed.timestamp_millis() as f64,
        Err(_) => f64::NAN,
    }
}

fn thread_str<'a>(thread: &'a Value, key: &str) -> Option<&'a str> {
    thread.get(key).and_then(Value::as_str)
}

fn inspect_for(parsed: &Value, id: &str, tracked_run: Option<&str>) -> Option<Inspected> {
    let thread = parsed.get("thread")?;
    let thread_id = thread_str(thread, "threadId")?;
    if thread_id.is_empty() || thread_id != id {
        return None;
    }
    let title_raw = thread_str(thread, "title")?;
    let thread_status = thread_str(thread, "status")?;
    let latest_run = match thread.get("latestRunId") {
        Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        _ => return None,
    };
    let active_run = match thread.get("activeRunId") {
        Some(Value::Null) | None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return None,
    };
    let runs = parsed.get("recentRuns")?.as_array()?.clone();
    for run in &runs {
        run.get("runId")?.as_str()?;
        run.get("status")?.as_str()?;
    }
    fn run_id_of(run: &Value) -> &str {
        run.get("runId").and_then(Value::as_str).unwrap_or_default()
    }
    fn run_status_of(run: &Value) -> &str {
        run.get("status").and_then(Value::as_str).unwrap_or_default()
    }
    let tracked = tracked_run.map(|want| {
        runs.iter().position(|run| run_id_of(run) == want)
    });
    let tracked_index = tracked.flatten();
    let ended = tracked_run.is_some()
        && tracked_index.is_none()
        && active_run.as_deref() != tracked_run
        && (runs.len() as u64) >= RUN_LIMIT;
    let active_index = active_run
        .as_ref()
        .and_then(|want| runs.iter().position(|run| run_id_of(run) == want));
    let completed_at_tracked = tracked_index
        .and_then(|index| runs.get(index))
        .is_some_and(|run| run_status_of(run) == "completed");
    let chosen = match (tracked_index, active_index) {
        (Some(tracked), Some(active))
            if completed_at_tracked && active < tracked =>
        {
            runs.get(active)
        }
        (Some(tracked), _) => runs.get(tracked),
        _ => None,
    };
    let newest = latest_run.as_ref().and_then(|want| {
        runs.iter().find(|run| run_id_of(run) == want)
    });
    let pr_url = thread
        .get("linkedPullRequest")
        .and_then(|value| value.get("url"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            thread
                .get("pullRequests")
                .and_then(Value::as_array)
                .and_then(|list| list.first())
                .and_then(|value| value.get("url"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let run_status = chosen.map(run_status_of);
    let latest = chosen
        .map(|run| run_id_of(run).to_owned())
        .or_else(|| tracked_run.map(str::to_owned))
        .or_else(|| latest_run.clone())
        .filter(|text| !text.is_empty());
    let snapshot = Snapshot {
        id: id.to_owned(),
        title: if title_raw.is_empty() {
            "Cloud agent".to_owned()
        } else {
            title_raw.to_owned()
        },
        url: thread_str(thread, "link").unwrap_or_default().to_owned(),
        status: if ended {
            CloudAgentStatus::Finished
        } else {
            status_of(run_status.unwrap_or(thread_status))
        },
        branch: thread_str(thread, "branch").filter(|text| !text.is_empty()).map(str::to_owned),
        pr_url: pr_url.filter(|text| !text.is_empty()),
        latest_run_id: latest,
    };
    let quiet_since = runs
        .iter()
        .map(|run| {
            parse_time_ms(
                run.get("completedAt")
                    .filter(|value| !value.is_null())
                    .or_else(|| run.get("requestedAt")),
            )
        })
        .fold(f64::NEG_INFINITY, f64::max);
    let now_ms = chrono::Utc::now().timestamp_millis() as f64;
    let held = run_status == Some("queued")
        && active_run.is_none()
        && now_ms - quiet_since > HOLD_MS;
    let queued = chosen.or(newest).is_some_and(|run| run_status_of(run) == "queued");
    Some(Inspected {
        snapshot,
        queued,
        held,
    })
}

fn title_of(prompt: &str) -> String {
    let first = prompt.trim().lines().next().unwrap_or_default().trim();
    let mut out = String::new();
    let mut used = 0usize;
    for ch in first.chars() {
        let width = ch.len_utf16();
        if used + width > 80 {
            break;
        }
        used += width;
        out.push(ch);
    }
    if out.is_empty() {
        "Cloud agent".to_owned()
    } else {
        out
    }
}

#[async_trait]
impl CloudAgentProvider for T3CodeCloudAgentProvider {
    fn describe(&self) -> CloudAgentInfo {
        CloudAgentInfo {
            id: "t3code".to_owned(),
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
        // Pictures need T3 Code's separate upload
        // flow, which this adapter does not speak.
        if !request.images.is_empty() {
            return Err(CloudAgentError::rejected(RejectReason::Invalid));
        }
        let title = title_of(&request.prompt);
        let mut body = serde_json::Map::new();
        body.insert("title".to_owned(), json!(title));
        match &request.repository {
            Some(repository) => {
                let project = self.project_for(repository, cx).await?;
                body.insert("projectId".to_owned(), json!(project));
                body.insert(
                    "workspaceStrategy".to_owned(),
                    json!({ "type": "worktree", "baseRef": "HEAD" }),
                );
            }
            None => {
                body.insert("scratch".to_owned(), json!(true));
            }
        }
        let message = if request.open_pr == Some(true) {
            format!("{}\n\n{}", request.prompt, OPEN_PR_NOTE)
        } else {
            request.prompt.clone()
        };
        body.insert("message".to_owned(), json!(message));
        body.insert("clientRequestId".to_owned(), json!(request.idempotency_key));
        let args = Value::Object(body);
        // Threads start on the default model; with
        // none set, on the first model offered. The
        // retry is the same idempotent launch.
        let parsed = match self.call("t3_thread_launch", args.clone(), cx, Some(needs_model)).await? {
            Some(value) => value,
            None => {
                let model = self.first_model(cx).await?;
                let mut retry = args.as_object().expect("object").clone();
                retry.insert("modelSelection".to_owned(), model);
                self.call_required("t3_thread_launch", Value::Object(retry), cx)
                    .await?
            }
        };
        let thread_id = parsed
            .get("threadId")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .ok_or(CloudAgentError::Unclear)?;
        let run_id = match parsed.get("runId") {
            Some(Value::Null) => None,
            Some(Value::String(text)) => {
                if text.is_empty() {
                    return Err(CloudAgentError::Unclear);
                }
                Some(text.clone())
            }
            _ => return Err(CloudAgentError::Unclear),
        };
        let status = match parsed.get("status") {
            Some(Value::Null) => "running",
            Some(Value::String(text)) => text,
            _ => return Err(CloudAgentError::Unclear),
        };
        Ok(Snapshot {
            id: thread_id.to_owned(),
            title,
            url: parsed
                .get("link")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            status: status_of(status),
            branch: None,
            pr_url: None,
            latest_run_id: run_id,
        })
    }

    async fn get(
        &self,
        id: &str,
        run: Option<&str>,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        let first = self.status_read_for(id, run, cx).await?;
        if !first.held {
            return Ok(first.snapshot);
        }
        // Read again, so a moment between two runs
        // is not taken for a hold.
        let second = self.status_read_for(id, run, cx).await?;
        if !second.held || second.snapshot.latest_run_id != first.snapshot.latest_run_id {
            return Ok(second.snapshot);
        }
        // A hold lasts until something releases it:
        // the agent ends here, and its run leaves
        // the queue so it cannot start unobserved.
        let dropped = match self
            .call(
                "t3_queue",
                json!({
                    "action": "cancel",
                    "threadId": id,
                    "queuedRunId": second.snapshot.latest_run_id.clone().unwrap_or_default(),
                }),
                cx,
                Some(not_queued),
            )
            .await
        {
            Ok(_) => true,
            Err(CloudAgentError::Rejected(RejectReason::Invalid)) => true,
            Err(error) => return Err(error),
        };
        if dropped {
            let mut snapshot = second.snapshot;
            snapshot.status = CloudAgentStatus::Failed;
            Ok(snapshot)
        } else {
            Ok(self.status_read_for(id, run, cx).await?.snapshot)
        }
    }

    async fn reply(
        &self,
        id: &str,
        request: &ReplyRequest,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        if !request.images.is_empty() {
            return Err(CloudAgentError::rejected(RejectReason::Invalid));
        }
        // Read first: no fallible call after the
        // send, and a failed read means nothing
        // was sent.
        let thread = self.inspect_snapshot_for(id, cx).await.map_err(|error| match error {
            CloudAgentError::Rejected(_) | CloudAgentError::RetryLater { .. } => error,
            CloudAgentError::Unclear => {
                CloudAgentError::retry_later(RetryReason::Unavailable, None)
            }
        })?;
        // Sends have no key: an ambiguous failure
        // is resolved by the run list, not a resend.
        let parsed = self
            .call_required(
                "t3_thread_send",
                json!({ "threadId": id, "message": request.prompt, "mode": "queue" }),
                cx,
            )
            .await?;
        let run_id = parsed
            .get("runId")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .ok_or(CloudAgentError::Unclear)?;
        let status = parsed
            .get("status")
            .and_then(Value::as_str)
            .ok_or(CloudAgentError::Unclear)?;
        Ok(Snapshot {
            status: status_of(status),
            latest_run_id: Some(run_id.to_owned()),
            ..thread
        })
    }

    async fn cancel(
        &self,
        id: &str,
        run: Option<&str>,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        let inspected = self.status_read_for(id, run, cx).await?;
        if inspected.snapshot.status != CloudAgentStatus::Running {
            return Ok(inspected.snapshot);
        }
        let target = inspected.snapshot.latest_run_id.clone();
        // Only the tracked run is stopped: a
        // thread-wide stop would hold every queued
        // message and end other work.
        let outcome = if inspected.queued {
            let mut args = json!({ "action": "cancel", "threadId": id });
            if let Some(target) = &target {
                args["queuedRunId"] = json!(target);
            }
            self.call("t3_queue", args, cx, Some(not_queued)).await
        } else {
            let mut args = json!({ "threadId": id });
            if let Some(target) = &target {
                args["runId"] = json!(target);
            }
            self.call_required("t3_thread_interrupt", args, cx).await.map(Some)
        };
        match outcome {
            Ok(_) => {}
            Err(CloudAgentError::Rejected(RejectReason::Invalid)) => {}
            Err(error) => return Err(error),
        }
        self.get(id, target.as_deref(), cx).await
    }
}

impl T3CodeCloudAgentProvider {
    async fn status_read_for(
        &self,
        id: &str,
        run: Option<&str>,
        cx: &CloudCallContext,
    ) -> Result<Inspected, CloudAgentError> {
        let parsed = self
            .call_required(
                "t3_thread_read",
                json!({ "threadId": id, "limit": 1, "runLimit": RUN_LIMIT }),
                cx,
            )
            .await
            .map_err(|error| match error {
                CloudAgentError::Rejected(RejectReason::Invalid) => {
                    CloudAgentError::rejected(RejectReason::NotFound)
                }
                other => other,
            })?;
        inspect_for(&parsed, id, run).ok_or(CloudAgentError::Unclear)
    }

    async fn inspect_snapshot_for(
        &self,
        id: &str,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        let parsed = self
            .call_required(
                "t3_thread_read",
                json!({ "threadId": id, "limit": 1, "runLimit": RUN_LIMIT }),
                cx,
            )
            .await?;
        inspect_for(&parsed, id, None)
            .map(|inspected| inspected.snapshot)
            .ok_or(CloudAgentError::Unclear)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_keys_match_ts() {
        assert_eq!(repository_key("HTTPS://GitHub.COM/Owner/Repo.git/"), "github.com/owner/repo");
        assert_eq!(repository_key("git@github.com:owner/repo"), "git@github.com:owner/repo");
    }

    #[test]
    fn failure_codes_map() {
        let content = json!([{
            "type": "text",
            "text": "{\"_tag\":\"OrchestratorMcpFailure\",\"code\":\"invalid_request\",\"message\":\"modelSelection is required\"}"
        }]);
        let failure = failure_of(Some(&content)).expect("failure");
        assert!(needs_model(&failure));
    }
}
